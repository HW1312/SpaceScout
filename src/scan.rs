use crate::analysis::{self, Analysis};
use crate::tree::{CLOUD, DIR, ERROR, HARDLINK, NONE, Node, Tree};
use rayon::prelude::*;
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const FILE_ATTRIBUTE_OFFLINE: u32 = 0x1000;
const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;
const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
pub(crate) const NOT_LOCAL: u32 =
    FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
/// Reparse tags with this bit (symlinks, junctions, mount points) point at other locations.
const NAME_SURROGATE: u32 = 0x2000_0000;

const SEEN_SHARDS: usize = 64;

#[derive(Default)]
pub struct Progress {
    pub files: AtomicU64,
    pub dirs: AtomicU64,
    /// Directories discovered so far vs. fully listed: the real measure of remaining work.
    pub dirs_found: AtomicU64,
    pub dirs_done: AtomicU64,
    pub bytes: AtomicU64,
    pub errors: AtomicU64,
    pub cancel: AtomicBool,
    pub current: Mutex<String>,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Method {
    /// Read the NTFS Master File Table directly.
    Mft,
    /// Listed every directory (no admin rights, or not NTFS).
    Directories,
}

pub fn default_threads() -> usize {
    // Directory listing is IO-bound; more threads than cores keeps NVMe queues busy.
    std::thread::available_parallelism().map_or(8, |n| n.get() * 2)
}

pub struct ScanResult {
    pub method: Method,
    pub tree: Tree,
    pub analysis: Analysis,
    pub elapsed: Duration,
    pub errors: u64,
    pub cancelled: bool,
}

struct Ctx<'a> {
    progress: &'a Progress,
    /// File IDs already counted, so hardlinked files (pnpm, WinSxS) only count once.
    seen: Vec<Mutex<HashSet<u64>>>,
}

impl Ctx<'_> {
    fn first_sighting(&self, id: u64) -> bool {
        let shard = (id.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58) as usize % SEEN_SHARDS;
        self.seen[shard].lock().unwrap().insert(id)
    }
}

struct FileScan {
    name: Box<str>,
    size: u64,
    modified: i64,
    flags: u8,
}

#[derive(Default)]
struct DirScan {
    name: Box<str>,
    size: u64,
    files: u64,
    modified: i64,
    flags: u8,
    file_list: Vec<FileScan>,
    dirs: Vec<DirScan>,
}

/// One directory entry, independent of which listing API produced it.
struct Entry {
    name: String,
    attrs: u32,
    reparse_tag: u32,
    /// FILETIME ticks.
    write_time: u64,
    /// Bytes actually allocated on disk.
    size: u64,
    file_id: Option<u64>,
}

pub fn run(root: PathBuf, progress: &Progress, threads: usize) -> ScanResult {
    let started = Instant::now();
    let pool = scan_pool(threads.max(1));

    if let Ok(tree) = pool.install(|| crate::mft::scan(&root, progress)) {
        let analysis = analysis::analyze(&tree);
        return ScanResult {
            method: Method::Mft,
            tree,
            analysis,
            elapsed: started.elapsed(),
            errors: 0,
            cancelled: progress.cancel.load(Relaxed),
        };
    }
    // The MFT attempt may have counted part of the volume before failing.
    for counter in [&progress.files, &progress.dirs, &progress.dirs_found, &progress.dirs_done, &progress.bytes] {
        counter.store(0, Relaxed);
    }

    let ctx = Ctx {
        progress,
        seen: (0..SEEN_SHARDS).map(|_| Mutex::default()).collect(),
    };
    progress.dirs_found.store(1, Relaxed);
    let mut top = pool.install(|| scan_dir(&root, &ctx));
    top.name = root.to_string_lossy().into();
    drop(ctx);

    let tree = build_tree(top, progress.files.load(Relaxed) + progress.dirs.load(Relaxed));
    let analysis = analysis::analyze(&tree);
    ScanResult {
        method: Method::Directories,
        tree,
        analysis,
        elapsed: started.elapsed(),
        errors: progress.errors.load(Relaxed),
        cancelled: progress.cancel.load(Relaxed),
    }
}

fn scan_pool(threads: usize) -> rayon::ThreadPool {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .stack_size(16 << 20)
        .build()
        .expect("thread pool")
}

pub(crate) fn filetime_to_unix(ft: u64) -> i64 {
    (ft / 10_000_000) as i64 - 11_644_473_600
}

fn scan_dir(path: &Path, ctx: &Ctx) -> DirScan {
    let p = ctx.progress;
    let mut dir = DirScan::default();
    if p.cancel.load(Relaxed) {
        p.dirs_done.fetch_add(1, Relaxed);
        return dir;
    }
    p.dirs.fetch_add(1, Relaxed);
    if let Ok(mut cur) = p.current.try_lock() {
        cur.clear();
        cur.push_str(&path.to_string_lossy());
    }

    let mut subdirs = Vec::new();
    let mut bytes = 0u64;
    let listed = list_dir(path, |e| {
        if e.attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 && e.reparse_tag & NAME_SURROGATE != 0 {
            // Symlinks and junctions point elsewhere; following them double-counts or loops.
            return;
        }
        let modified = filetime_to_unix(e.write_time);
        if e.attrs & FILE_ATTRIBUTE_DIRECTORY != 0 {
            subdirs.push((path.join(&e.name), e.name.into_boxed_str(), modified));
            return;
        }
        let (size, flags) = if e.attrs & NOT_LOCAL != 0 {
            (0, CLOUD)
        } else if e.file_id.is_some_and(|id| !ctx.first_sighting(id)) {
            (0, HARDLINK)
        } else {
            (e.size, 0)
        };
        bytes += size;
        dir.modified = dir.modified.max(modified);
        dir.file_list.push(FileScan { name: e.name.into_boxed_str(), size, modified, flags });
    });
    if listed.is_err() {
        dir.flags |= ERROR;
        p.errors.fetch_add(1, Relaxed);
    }
    p.files.fetch_add(dir.file_list.len() as u64, Relaxed);
    p.bytes.fetch_add(bytes, Relaxed);
    p.dirs_found.fetch_add(subdirs.len() as u64, Relaxed);
    p.dirs_done.fetch_add(1, Relaxed);

    dir.dirs = subdirs
        .into_par_iter()
        .map(|(sub_path, name, modified)| {
            let mut sub = scan_dir(&sub_path, ctx);
            sub.name = name;
            sub.modified = sub.modified.max(modified);
            sub
        })
        .collect();

    dir.size = bytes + dir.dirs.iter().map(|d| d.size).sum::<u64>();
    dir.files = dir.file_list.len() as u64 + dir.dirs.iter().map(|d| d.files).sum::<u64>();
    for d in &dir.dirs {
        dir.modified = dir.modified.max(d.modified);
        if d.flags & ERROR != 0 {
            dir.flags |= ERROR;
        }
    }
    dir
}

fn list_dir(path: &Path, mut f: impl FnMut(Entry)) -> std::io::Result<()> {
    match native::list(path, &mut f) {
        Err(e) if e.kind() != std::io::ErrorKind::PermissionDenied => list_dir_std(path, &mut f),
        r => r,
    }
}

/// Fallback for file systems that can't do bulk ID listings (FAT, some network shares).
fn list_dir_std(path: &Path, f: &mut impl FnMut(Entry)) -> std::io::Result<()> {
    for entry in fs::read_dir(path)? {
        let Ok(entry) = entry else { continue };
        let Ok(md) = entry.metadata() else { continue };
        let ft = md.file_type();
        f(Entry {
            name: entry.file_name().to_string_lossy().into_owned(),
            attrs: md.file_attributes(),
            reparse_tag: if ft.is_symlink() { NAME_SURROGATE } else { 0 },
            write_time: md.last_write_time(),
            size: md.len(),
            file_id: None,
        });
    }
    Ok(())
}

mod native {
    use super::Entry;
    use std::ffi::c_void;
    use std::path::Path;
    use std::ptr::{addr_of, null, null_mut};
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_BOTH_DIR_INFO, FILE_LIST_DIRECTORY,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileIdBothDirectoryInfo,
        GetFileInformationByHandleEx, OPEN_EXISTING,
    };

    /// `\\?\` prefix lifts the 260-character path limit.
    fn long_path(path: &Path) -> Vec<u16> {
        let s = path.to_string_lossy();
        let prefixed = if s.starts_with(r"\\?\") {
            s.into_owned()
        } else if let Some(unc) = s.strip_prefix(r"\\") {
            format!(r"\\?\UNC\{unc}")
        } else {
            format!(r"\\?\{s}")
        };
        prefixed.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Lists a directory in 64 KB batches, getting file IDs and allocated sizes for free.
    pub fn list(path: &Path, f: &mut impl FnMut(Entry)) -> std::io::Result<()> {
        let wide = long_path(path);
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }

        let mut buf = vec![0u64; 8192];
        let result = loop {
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    handle,
                    FileIdBothDirectoryInfo,
                    buf.as_mut_ptr() as *mut c_void,
                    (buf.len() * 8) as u32,
                )
            };
            if ok == 0 {
                let err = std::io::Error::last_os_error();
                break if err.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) { Ok(()) } else { Err(err) };
            }
            let base = buf.as_ptr() as *const u8;
            let mut offset = 0usize;
            loop {
                let info = unsafe { &*(base.add(offset) as *const FILE_ID_BOTH_DIR_INFO) };
                let name = unsafe {
                    std::slice::from_raw_parts(
                        addr_of!(info.FileName) as *const u16,
                        info.FileNameLength as usize / 2,
                    )
                };
                if name != [b'.' as u16] && name != [b'.' as u16, b'.' as u16] {
                    f(Entry {
                        name: String::from_utf16_lossy(name),
                        attrs: info.FileAttributes,
                        // For reparse points the EA size field carries the reparse tag instead.
                        reparse_tag: info.EaSize,
                        write_time: info.LastWriteTime as u64,
                        size: info.AllocationSize.max(0) as u64,
                        file_id: Some(info.FileId as u64),
                    });
                }
                if info.NextEntryOffset == 0 {
                    break;
                }
                offset += info.NextEntryOffset as usize;
            }
        };
        unsafe { CloseHandle(handle) };
        result
    }
}

enum Item {
    Dir(DirScan),
    File(FileScan),
}

impl Item {
    fn size(&self) -> u64 {
        match self {
            Item::Dir(d) => d.size,
            Item::File(f) => f.size,
        }
    }
}

/// Flattens the scan into a breadth-first arena so siblings sit next to each other.
fn build_tree(root: DirScan, capacity_hint: u64) -> Tree {
    let mut nodes = Vec::with_capacity(capacity_hint as usize + 1);
    let mut queue = VecDeque::new();

    let DirScan { name, size, files, modified, flags, file_list, dirs } = root;
    nodes.push(Node {
        name,
        size,
        files,
        modified,
        parent: NONE,
        first_child: NONE,
        child_count: 0,
        flags: flags | DIR,
    });
    queue.push_back((0u32, file_list, dirs));

    while let Some((id, file_list, dirs)) = queue.pop_front() {
        let mut items: Vec<Item> = dirs
            .into_iter()
            .map(Item::Dir)
            .chain(file_list.into_iter().map(Item::File))
            .collect();
        if items.is_empty() {
            continue;
        }
        items.sort_unstable_by_key(|it| std::cmp::Reverse(it.size()));
        nodes[id as usize].first_child = nodes.len() as u32;
        nodes[id as usize].child_count = items.len() as u32;

        for item in items {
            let child = nodes.len() as u32;
            match item {
                Item::File(f) => nodes.push(Node {
                    name: f.name,
                    size: f.size,
                    files: 1,
                    modified: f.modified,
                    parent: id,
                    first_child: NONE,
                    child_count: 0,
                    flags: f.flags,
                }),
                Item::Dir(d) => {
                    let DirScan { name, size, files, modified, flags, file_list, dirs } = d;
                    nodes.push(Node {
                        name,
                        size,
                        files,
                        modified,
                        parent: id,
                        first_child: NONE,
                        child_count: 0,
                        flags: flags | DIR,
                    });
                    queue.push_back((child, file_list, dirs));
                }
            }
        }
    }
    Tree { nodes }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardlinks_count_once() {
        let dir = std::env::temp_dir().join(format!("spacescout-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("a")).unwrap();
        fs::create_dir_all(dir.join("b")).unwrap();
        fs::write(dir.join("a").join("big.bin"), vec![7u8; 1 << 20]).unwrap();
        fs::hard_link(dir.join("a").join("big.bin"), dir.join("b").join("link.bin")).unwrap();
        fs::write(dir.join("empty.txt"), b"").unwrap();

        let res = run(dir.clone(), &Progress::default(), 4);
        let root = res.tree.get(Tree::ROOT);
        assert_eq!(root.files, 3);
        assert!(root.size >= 1 << 20 && root.size < 2 << 20, "size {}", root.size);
        let links = res.tree.nodes.iter().filter(|n| n.flags & HARDLINK != 0).count();
        assert_eq!(links, 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Read-only timing of the directory walk with different thread counts.
    /// Run: cargo test --release bench_threads -- --ignored --nocapture
    /// Optional: SPACESCOUT_BENCH_PATH=<folder>, SPACESCOUT_BENCH_THREADS=4,8,16
    #[test]
    #[ignore]
    fn bench_threads() {
        let root = std::env::var_os("SPACESCOUT_BENCH_PATH")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
            .expect("no bench path");
        let counts: Vec<usize> = std::env::var("SPACESCOUT_BENCH_THREADS")
            .unwrap_or_else(|_| "4,8,16,32,64".into())
            .split(',')
            .filter_map(|t| t.trim().parse().ok())
            .filter(|&t| (1..=64).contains(&t))
            .collect();

        let walk = |threads: usize| {
            let progress = Progress::default();
            let ctx = Ctx { progress: &progress, seen: (0..SEEN_SHARDS).map(|_| Mutex::default()).collect() };
            let started = Instant::now();
            let top = scan_pool(threads).install(|| scan_dir(&root, &ctx));
            let elapsed = started.elapsed();
            drop(top);
            (elapsed, progress.files.load(Relaxed), progress.dirs.load(Relaxed))
        };

        println!("Ordner: {}", root.display());
        let (t, files, dirs) = walk(16);
        println!("Aufwaermen: {:.2} s, {files} Dateien, {dirs} Ordner", t.as_secs_f64());

        let mut results: Vec<(usize, Vec<f64>)> = counts.iter().map(|&c| (c, Vec::new())).collect();
        for round in 0..2 {
            let order: Vec<usize> = if round == 0 { (0..counts.len()).collect() } else { (0..counts.len()).rev().collect() };
            for i in order {
                let (t, _, _) = walk(results[i].0);
                println!("  Runde {} · {:>2} Threads: {:.2} s", round + 1, results[i].0, t.as_secs_f64());
                results[i].1.push(t.as_secs_f64());
            }
        }
        println!("
Ergebnis (Mittel aus 2 Runden):");
        for (threads, times) in &results {
            let avg = times.iter().sum::<f64>() / times.len() as f64;
            println!("  {threads:>2} Threads: {avg:.2} s  ({:.0} Dateien/s)", files as f64 / avg);
        }
    }
}
