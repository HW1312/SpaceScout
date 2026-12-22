//! Deleting: permanently with progress (own parallel walk) or into the recycle bin.

use crate::sys;
use rayon::prelude::*;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::Duration;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY, FILE_SHARE_READ, FILE_SHARE_WRITE,
};

const THREADS: usize = 8;
/// Something may still be writing into a folder while it is being emptied.
const NOT_EMPTY_RETRIES: u32 = 5;

#[derive(Default)]
pub struct Progress {
    pub files: AtomicU64,
    pub bytes: AtomicU64,
    pub cancel: AtomicBool,
}

/// What is still on disk below a deleted path.
#[derive(Debug, PartialEq)]
pub enum Left {
    /// Untouched, or unknown because it could not be read.
    Whole,
    /// The folder itself remains, with only these entries in it.
    Contents(Vec<(String, Left)>),
}

pub struct Outcome {
    /// `None` when everything is gone.
    pub left: Option<Left>,
    pub failed: u64,
    pub first_error: Option<String>,
}

struct Ctx<'a> {
    progress: &'a Progress,
    failed: AtomicU64,
    first_error: Mutex<Option<String>>,
}

impl Ctx<'_> {
    fn fail(&self, path: &Path, e: &io::Error) {
        self.failed.fetch_add(1, Relaxed);
        self.first_error.lock().unwrap().get_or_insert_with(|| format!("{}: {e}", path.display()));
    }
}

/// Deletes without the recycle bin. Keeps going past files that are in use, and never follows
/// symlinks or junctions (pnpm's node_modules is full of them).
pub fn permanently(path: &Path, progress: &Progress) -> Outcome {
    let ctx = Ctx { progress, failed: AtomicU64::new(0), first_error: Mutex::new(None) };
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(THREADS)
        .stack_size(16 << 20)
        .start_handler(|_| sys::background_priority())
        .build();
    let left = match (pool, fs::symlink_metadata(path)) {
        (Ok(pool), Ok(md)) => pool.install(|| remove(path, &md, &ctx)),
        (_, Err(e)) if e.kind() == ErrorKind::NotFound => None,
        (_, Err(e)) => {
            ctx.fail(path, &e);
            Some(Left::Whole)
        }
        (Err(e), _) => {
            ctx.fail(path, &io::Error::other(e));
            Some(Left::Whole)
        }
    };
    Outcome { left, failed: ctx.failed.into_inner(), first_error: ctx.first_error.into_inner().unwrap() }
}

fn remove(path: &Path, md: &Metadata, ctx: &Ctx) -> Option<Left> {
    if ctx.progress.cancel.load(Relaxed) {
        return Some(Left::Whole);
    }
    if md.is_dir() && !md.file_type().is_symlink() {
        return remove_dir(path, md, ctx);
    }
    let result = if md.file_type().is_symlink() {
        // Remove the link itself; directory links need remove_dir, file links remove_file.
        fs::remove_dir(path).or_else(|_| fs::remove_file(path))
    } else {
        unlink(path, md, |p| fs::remove_file(p))
    };
    match result {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            ctx.fail(path, &e);
            Some(Left::Whole)
        }
        _ => {
            ctx.progress.files.fetch_add(1, Relaxed);
            ctx.progress.bytes.fetch_add(md.len(), Relaxed);
            None
        }
    }
}

fn remove_dir(path: &Path, md: &Metadata, ctx: &Ctx) -> Option<Left> {
    let mut attempt = 0;
    loop {
        // Held while the contents are deleted, so nobody can swap the folder for a junction.
        let listed = pin(path).and_then(|pin| Ok((pin, list(path)?)));
        let (pin, entries) = match listed {
            Ok(l) => l,
            Err(e) if e.kind() == ErrorKind::NotFound => return None,
            Err(e) => {
                ctx.fail(path, &e);
                return Some(Left::Whole);
            }
        };
        let left: Vec<(String, Left)> = entries
            .par_iter()
            .filter_map(|(p, md)| {
                let name = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
                remove(p, md, ctx).map(|l| (name, l))
            })
            .collect();
        drop(pin);
        if !left.is_empty() {
            return Some(Left::Contents(left));
        }
        match unlink(path, md, |p| fs::remove_dir(p)) {
            Ok(()) => return None,
            Err(e) if e.kind() == ErrorKind::NotFound => return None,
            Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty && attempt < NOT_EMPTY_RETRIES => {
                std::thread::sleep(Duration::from_millis(20 << attempt));
                attempt += 1;
            }
            Err(e) => {
                ctx.fail(path, &e);
                return Some(Left::Contents(Vec::new()));
            }
        }
    }
}

fn pin(path: &Path) -> io::Result<File> {
    let dir = OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    if dir.metadata()?.file_type().is_symlink() {
        return Err(io::Error::other("Ordner wurde durch eine Verknüpfung ersetzt"));
    }
    Ok(dir)
}

fn list(path: &Path) -> io::Result<Vec<(PathBuf, Metadata)>> {
    fs::read_dir(path)?.map(|e| e.and_then(|e| Ok((e.path(), e.metadata()?)))).collect()
}

/// Runs `f`, and once more without the read-only attribute if that was in the way.
fn unlink(path: &Path, md: &Metadata, f: impl Fn(&Path) -> io::Result<()>) -> io::Result<()> {
    match f(path) {
        Err(e) if e.kind() == ErrorKind::PermissionDenied && md.permissions().readonly() => {
            let mut perms = md.permissions();
            #[allow(clippy::permissions_set_readonly_false)] // Windows only
            perms.set_readonly(false);
            fs::set_permissions(path, perms)?;
            f(path)
        }
        r => r,
    }
}

/// Windows gives no progress for this, it is one single step.
pub fn to_recycle_bin(path: &Path) -> Outcome {
    let result = trash::delete(path);
    let gone = matches!(fs::symlink_metadata(path), Err(e) if e.kind() == ErrorKind::NotFound);
    if gone {
        return Outcome { left: None, failed: 0, first_error: None };
    }
    Outcome { left: Some(Left::Whole), failed: 1, first_error: result.err().map(|e| e.to_string()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// A fresh folder in the temp directory, removed at the end of the test.
    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Self {
            let base = std::env::temp_dir().join(format!("spacescout-del-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&base);
            fs::create_dir_all(&base).unwrap();
            Temp(base)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn junction(link: &Path, target: &Path) {
        let out = Command::new("cmd").args(["/C", "mklink", "/J"]).arg(link).arg(target).output().unwrap();
        assert!(out.status.success(), "mklink /J failed");
    }

    fn set_readonly(path: &Path) {
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(path, perms).unwrap();
    }

    /// The junction target must survive.
    #[test]
    fn permanent_delete_never_follows_junctions() {
        let t = Temp::new("junction");
        let (store, victim) = (t.0.join("store"), t.0.join("victim"));
        fs::create_dir_all(&store).unwrap();
        fs::write(store.join("keep.txt"), b"must survive").unwrap();
        fs::create_dir_all(victim.join("sub").join("deep")).unwrap();
        fs::write(victim.join("sub").join("deep").join("a.bin"), vec![1u8; 4096]).unwrap();
        fs::write(victim.join("readonly.txt"), b"x").unwrap();
        set_readonly(&victim.join("readonly.txt"));
        set_readonly(&victim.join("sub"));
        junction(&victim.join("sub").join("linked"), &store);
        junction(&victim.join("top-link"), &store);

        let progress = Progress::default();
        let out = permanently(&victim, &progress);

        assert_eq!((out.left, out.first_error), (None, None));
        assert!(!victim.exists());
        assert_eq!(progress.files.load(Relaxed), 4);
        assert_eq!(fs::read(store.join("keep.txt")).unwrap(), b"must survive");
    }

    #[test]
    fn a_locked_file_does_not_stop_the_rest() {
        let t = Temp::new("locked");
        let victim = t.0.join("victim");
        for d in ["a", "b"] {
            fs::create_dir_all(victim.join(d)).unwrap();
            fs::write(victim.join(d).join("1.bin"), b"1").unwrap();
            fs::write(victim.join(d).join("2.bin"), b"2").unwrap();
        }
        let lock = OpenOptions::new().read(true).share_mode(0).open(victim.join("a").join("1.bin")).unwrap();

        let out = permanently(&victim, &Progress::default());
        let left = Left::Contents(vec![("a".into(), Left::Contents(vec![("1.bin".into(), Left::Whole)]))]);
        assert_eq!(out.left, Some(left));
        assert_eq!(out.failed, 1);
        assert!(out.first_error.unwrap().contains("1.bin"));
        assert!(!victim.join("b").exists() && !victim.join("a").join("2.bin").exists());

        drop(lock);
        assert_eq!(permanently(&victim, &Progress::default()).left, None);
    }

    #[test]
    fn cancelled_delete_leaves_everything() {
        let t = Temp::new("cancel");
        fs::write(t.0.join("a.bin"), b"1").unwrap();
        let progress = Progress::default();
        progress.cancel.store(true, Relaxed);
        assert_eq!(permanently(&t.0, &progress).left, Some(Left::Whole));
        assert!(t.0.join("a.bin").exists());
    }
}
