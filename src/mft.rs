//! Fast path: read the NTFS Master File Table in one sequential pass instead of
//! listing every directory. Needs admin rights; the volume is opened read-only.
//! Any failure returns `Err` and the caller falls back to the directory walker.

use crate::scan::{NOT_LOCAL, Progress, filetime_to_unix};
use crate::tree::{CLOUD, DIR, HARDLINK, NONE, Node, Tree};
use rayon::prelude::*;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::io::{Error, ErrorKind, Result};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_BEGIN, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    ReadFile, SetFilePointerEx,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

const GENERIC_READ: u32 = 0x8000_0000;
const FSCTL_GET_NTFS_VOLUME_DATA: u32 = 0x0009_0064;
const ROOT_RECORD: u32 = 5;
/// $BadClus has a sparse stream as large as the volume; it occupies nothing useful.
const BADCLUS_RECORD: usize = 8;
const CHUNK: u64 = 8 << 20;
const IN_USE: u16 = 1;
const IS_DIR: u16 = 2;

const ATTR_STANDARD_INFORMATION: u32 = 0x10;
const ATTR_FILE_NAME: u32 = 0x30;
const ATTR_DATA: u32 = 0x80;
const ATTR_INDEX_ALLOCATION: u32 = 0xA0;
const ATTR_END: u32 = 0xFFFF_FFFF;
const ATTR_COMPRESSED: u16 = 0x0001;
const ATTR_SPARSE: u16 = 0x8000;
const NS_DOS: u8 = 2;

struct Volume(HANDLE);

// The handle is only used by one thread at a time (the reader).
unsafe impl Send for Volume {}
unsafe impl Sync for Volume {}

impl Drop for Volume {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

impl Volume {
    fn open(letter: char) -> Result<Volume> {
        let path: Vec<u16> = format!(r"\\.\{letter}:").encode_utf16().chain(Some(0)).collect();
        let h = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null(),
                OPEN_EXISTING,
                0,
                null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return Err(Error::last_os_error());
        }
        Ok(Volume(h))
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        if unsafe { SetFilePointerEx(self.0, offset as i64, null_mut(), FILE_BEGIN) } == 0 {
            return Err(Error::last_os_error());
        }
        let mut done = 0usize;
        while done < buf.len() {
            let mut read = 0u32;
            let want = (buf.len() - done).min(u32::MAX as usize) as u32;
            let ok = unsafe { ReadFile(self.0, buf[done..].as_mut_ptr(), want, &mut read, null_mut()) };
            if ok == 0 {
                return Err(Error::last_os_error());
            }
            if read == 0 {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            done += read as usize;
        }
        Ok(())
    }
}

struct VolumeData {
    bytes_per_sector: u64,
    bytes_per_cluster: u64,
    record_size: u64,
    mft_valid_len: u64,
    mft_start_lcn: u64,
}

fn volume_data(vol: &Volume) -> Result<VolumeData> {
    let mut out = [0u8; 256];
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            vol.0,
            FSCTL_GET_NTFS_VOLUME_DATA,
            null(),
            0,
            out.as_mut_ptr() as *mut c_void,
            out.len() as u32,
            &mut returned,
            null_mut(),
        )
    };
    if ok == 0 || returned < 96 {
        return Err(Error::new(ErrorKind::Unsupported, "kein NTFS"));
    }
    let d = VolumeData {
        bytes_per_sector: u32_at(&out, 40).unwrap_or(0) as u64,
        bytes_per_cluster: u32_at(&out, 44).unwrap_or(0) as u64,
        record_size: u32_at(&out, 48).unwrap_or(0) as u64,
        mft_valid_len: u64_at(&out, 56).unwrap_or(0),
        mft_start_lcn: u64_at(&out, 64).unwrap_or(0),
    };
    let sane = d.bytes_per_sector >= 512
        && d.record_size >= 1024
        && d.record_size % 512 == 0
        // A record split across two MFT extents would need stitching; just fall back instead.
        && d.bytes_per_cluster >= d.record_size
        && d.bytes_per_cluster % d.record_size == 0;
    if !sane {
        return Err(Error::new(ErrorKind::Unsupported, "ungewöhnliche NTFS-Geometrie"));
    }
    Ok(d)
}

// ---------------------------------------------------------------- byte helpers

fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}

fn u64_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?))
}

/// Restores the last two bytes of each 512-byte stride from the update sequence array.
/// Returns false for torn or foreign records, which are then skipped.
fn apply_fixups(rec: &mut [u8]) -> bool {
    if rec.get(0..4) != Some(b"FILE") {
        return false;
    }
    let (Some(usa_off), Some(usa_count)) = (u16_at(rec, 4), u16_at(rec, 6)) else { return false };
    let (usa_off, usa_count) = (usa_off as usize, usa_count as usize);
    if usa_count < 2 || usa_off + usa_count * 2 > rec.len() || (usa_count - 1) * 512 > rec.len() {
        return false;
    }
    let usn = [rec[usa_off], rec[usa_off + 1]];
    for i in 1..usa_count {
        let p = i * 512 - 2;
        if rec[p..p + 2] != usn {
            return false;
        }
        rec[p] = rec[usa_off + 2 * i];
        rec[p + 1] = rec[usa_off + 2 * i + 1];
    }
    true
}

/// Decodes a non-resident attribute's run list into (lcn, clusters); lcn is None for sparse runs.
fn data_runs(b: &[u8]) -> Vec<(Option<u64>, u64)> {
    let mut out = Vec::new();
    let mut i = 0;
    let mut lcn: i64 = 0;
    while let Some(&header) = b.get(i) {
        if header == 0 {
            break;
        }
        let len_size = (header & 0x0F) as usize;
        let off_size = (header >> 4) as usize;
        i += 1;
        if len_size == 0 || len_size > 8 || off_size > 8 || i + len_size + off_size > b.len() {
            break;
        }
        let mut len = 0u64;
        for k in 0..len_size {
            len |= (b[i + k] as u64) << (8 * k);
        }
        i += len_size;
        if off_size == 0 {
            out.push((None, len));
            continue;
        }
        let mut off = 0i64;
        for k in 0..off_size {
            off |= (b[i + k] as i64) << (8 * k);
        }
        // Sign-extend the variable-width delta.
        let shift = 64 - 8 * off_size as u32;
        off = (off << shift) >> shift;
        i += off_size;
        lcn += off;
        if lcn < 0 {
            break;
        }
        out.push((Some(lcn as u64), len));
    }
    out
}

/// Attributes of one attribute record header we care about.
struct Attr<'a> {
    kind: u32,
    non_resident: bool,
    name_len: u8,
    flags: u16,
    raw: &'a [u8],
}

fn attributes(rec: &[u8]) -> impl Iterator<Item = Attr<'_>> {
    let used = (u32_at(rec, 24).unwrap_or(0) as usize).min(rec.len());
    let mut off = u16_at(rec, 20).unwrap_or(u16::MAX) as usize;
    std::iter::from_fn(move || {
        let kind = u32_at(rec, off)?;
        let len = u32_at(rec, off + 4)? as usize;
        if kind == ATTR_END || len < 24 || off + len > used {
            return None;
        }
        let raw = &rec[off..off + len];
        off += len;
        Some(Attr {
            kind,
            non_resident: raw[8] != 0,
            name_len: raw[9],
            flags: u16_at(raw, 12)?,
            raw,
        })
    })
}

fn resident_value<'a>(a: &Attr<'a>) -> Option<&'a [u8]> {
    let len = u32_at(a.raw, 16)? as usize;
    let off = u16_at(a.raw, 20)? as usize;
    a.raw.get(off..off + len)
}

/// What one MFT record contributes. Extension records add to their base record.
struct Parsed {
    target: u32,
    is_base: bool,
    is_dir: bool,
    names: Vec<(u32, u8, Box<str>)>,
    allocated: u64,
    info: Option<(i64, u32)>,
}

fn parse_record(rec: &[u8], number: u32) -> Option<Parsed> {
    let flags = u16_at(rec, 22)?;
    if flags & IN_USE == 0 {
        return None;
    }
    let base = u64_at(rec, 32)? & 0xFFFF_FFFF_FFFF;
    let mut p = Parsed {
        target: if base == 0 { number } else { u32::try_from(base).ok()? },
        is_base: base == 0,
        is_dir: flags & IS_DIR != 0,
        names: Vec::new(),
        allocated: 0,
        info: None,
    };
    for a in attributes(rec) {
        match a.kind {
            ATTR_STANDARD_INFORMATION if !a.non_resident => {
                let v = resident_value(&a)?;
                p.info = Some((filetime_to_unix(u64_at(v, 8)?), u32_at(v, 32)?));
            }
            ATTR_FILE_NAME if !a.non_resident => {
                let Some(v) = resident_value(&a) else { continue };
                let (Some(parent), Some(&len), Some(&ns)) = (u64_at(v, 0), v.get(64), v.get(65)) else { continue };
                let Some(raw) = v.get(66..66 + len as usize * 2) else { continue };
                let units: Vec<u16> = raw.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                let parent = (parent & 0xFFFF_FFFF_FFFF) as u32;
                p.names.push((parent, ns, String::from_utf16_lossy(&units).into_boxed_str()));
            }
            // All $DATA streams count (alternate data streams use real disk space too), and so
            // does a directory's own index. Allocation sizes are only valid in a stream's first extent.
            ATTR_DATA | ATTR_INDEX_ALLOCATION if a.non_resident && u64_at(a.raw, 16) == Some(0) => {
                let compressed_or_sparse = a.flags & (ATTR_COMPRESSED | ATTR_SPARSE) != 0;
                let size = if compressed_or_sparse && a.raw.len() >= 72 {
                    u64_at(a.raw, 64)
                } else {
                    u64_at(a.raw, 40)
                };
                p.allocated += size.unwrap_or(0);
            }
            _ => {}
        }
    }
    Some(p)
}

/// MFT record of `$MFT` itself tells where the (possibly fragmented) table lives.
fn mft_extents(vol: &Volume, d: &VolumeData) -> Result<Vec<(Option<u64>, u64)>> {
    let read_len = d.record_size.div_ceil(d.bytes_per_sector) * d.bytes_per_sector;
    let mut buf = vec![0u8; read_len as usize];
    vol.read_at(d.mft_start_lcn * d.bytes_per_cluster, &mut buf)?;
    let rec = &mut buf[..d.record_size as usize];
    if !apply_fixups(rec) {
        return Err(Error::new(ErrorKind::InvalidData, "MFT-Eintrag 0 ungültig"));
    }
    attributes(rec)
        .find(|a| a.kind == ATTR_DATA && a.non_resident && a.name_len == 0)
        .and_then(|a| {
            let runs_off = u16_at(a.raw, 32)? as usize;
            Some(data_runs(a.raw.get(runs_off..)?))
        })
        .filter(|runs| !runs.is_empty())
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, "MFT-Datenläufe fehlen"))
}

// ---------------------------------------------------------------- assembling

#[derive(Default)]
struct Rec {
    name: Option<Box<str>>,
    name_ns: u8,
    parent: u32,
    attrs: u32,
    size: u64,
    modified: i64,
    flags: u8,
}

/// Hardlinks beyond the first name of a file: (record, parent, name).
type Extra = (u32, u32, Box<str>);

fn merge(recs: &mut [Rec], extras: &mut Vec<Extra>, p: Parsed) {
    let Some(r) = recs.get_mut(p.target as usize) else { return };
    if p.is_base && p.is_dir {
        r.flags |= DIR;
    }
    if let Some((modified, attrs)) = p.info {
        r.modified = modified;
        r.attrs = attrs;
    }
    r.size += p.allocated;
    for (parent, ns, name) in p.names {
        match &r.name {
            None => {
                r.name = Some(name);
                r.name_ns = ns;
                r.parent = parent;
            }
            // 8.3 short names are aliases, not separate links.
            Some(_) if ns == NS_DOS => {}
            Some(_) if r.name_ns == NS_DOS => {
                r.name = Some(name);
                r.name_ns = ns;
                r.parent = parent;
            }
            Some(existing) => {
                if (r.parent, &**existing) != (parent, &*name) && r.flags & DIR == 0 {
                    extras.push((p.target, parent, name));
                }
            }
        }
    }
}

pub fn scan(root: &Path, progress: &Progress) -> Result<Tree> {
    let root_str = root.to_string_lossy();
    let b = root_str.as_bytes();
    if b.len() < 2 || b[1] != b':' || !b[0].is_ascii_alphabetic() {
        return Err(Error::new(ErrorKind::Unsupported, "kein lokales Laufwerk"));
    }
    let vol = Volume::open(b[0] as char)?;
    let d = volume_data(&vol)?;
    let extents = mft_extents(&vol, &d)?;
    let total = d.mft_valid_len / d.record_size;
    if total == 0 || total > u32::MAX as u64 / 2 {
        return Err(Error::new(ErrorKind::InvalidData, "MFT-Größe unplausibel"));
    }

    progress.dirs_found.store(total, Relaxed);
    if let Ok(mut cur) = progress.current.lock() {
        *cur = format!("Lese Master File Table von {} ({} Einträge) …", &root_str[..2], total);
    }

    let mut recs: Vec<Rec> = (0..total).map(|_| Rec::default()).collect();
    let mut extras: Vec<Extra> = Vec::new();
    let rec_size = d.record_size as usize;

    std::thread::scope(|s| -> Result<()> {
        let (tx, rx) = mpsc::sync_channel::<(u64, Vec<u8>)>(4);
        let vol = &vol;
        let d = &d;
        let reader = s.spawn(move || -> Result<()> {
            let mut record = 0u64;
            for &(lcn, clusters) in &extents {
                let mut left = clusters * d.bytes_per_cluster;
                let mut pos = lcn.map(|l| l * d.bytes_per_cluster);
                while left > 0 && record < total {
                    if progress.cancel.load(Relaxed) {
                        return Ok(());
                    }
                    let n = left.min(CHUNK);
                    let mut buf = vec![0u8; n as usize];
                    if let Some(p) = pos {
                        vol.read_at(p, &mut buf)?;
                        pos = Some(p + n);
                    }
                    if tx.send((record, buf)).is_err() {
                        return Ok(());
                    }
                    record += n / d.record_size;
                    left -= n;
                }
            }
            Ok(())
        });

        for (first, mut buf) in rx {
            let parsed: Vec<Parsed> = buf
                .par_chunks_mut(rec_size)
                .enumerate()
                .filter_map(|(i, rec)| {
                    let number = first + i as u64;
                    if number >= total || !apply_fixups(rec) {
                        return None;
                    }
                    parse_record(rec, number as u32)
                })
                .collect();
            let mut files = 0;
            let mut bytes = 0;
            for mut p in parsed {
                if p.target as usize == BADCLUS_RECORD {
                    p.allocated = 0;
                }
                if p.is_base && !p.is_dir {
                    files += 1;
                }
                bytes += p.allocated;
                merge(&mut recs, &mut extras, p);
            }
            progress.files.fetch_add(files, Relaxed);
            progress.bytes.fetch_add(bytes, Relaxed);
            progress.dirs_done.fetch_add((buf.len() / rec_size) as u64, Relaxed);
        }
        reader.join().map_err(|_| Error::other("Lesethread abgestürzt"))?
    })?;

    if let Ok(mut cur) = progress.current.lock() {
        *cur = "Baue Ordnerbaum auf …".into();
    }
    build(root, &mut recs, extras, progress)
}

/// Link ids: `0..total` are records under their primary name, `total + i` is `extras[i]`.
fn build(root: &Path, recs: &mut [Rec], mut extras: Vec<Extra>, progress: &Progress) -> Result<Tree> {
    let total = recs.len();
    let link_rec = |extras: &[Extra], l: u32| if (l as usize) < total { l } else { extras[l as usize - total].0 };

    // Children as compressed adjacency lists.
    let mut counts = vec![0u32; total + 1];
    let each_child = |f: &mut dyn FnMut(u32, u32)| {
        for (i, r) in recs.iter().enumerate() {
            if r.name.is_some() && r.parent as usize != i && (r.parent as usize) < total {
                f(r.parent, i as u32);
            }
        }
        for (j, e) in extras.iter().enumerate() {
            if (e.1 as usize) < total {
                f(e.1, (total + j) as u32);
            }
        }
    };
    each_child(&mut |parent, _| counts[parent as usize + 1] += 1);
    for i in 1..counts.len() {
        counts[i] += counts[i - 1];
    }
    let mut fill = counts.clone();
    let mut kids = vec![0u32; *counts.last().unwrap() as usize];
    each_child(&mut |parent, link| {
        kids[fill[parent as usize] as usize] = link;
        fill[parent as usize] += 1;
    });
    let children = |r: u32| children_of(&kids, &counts, r);

    let start = find_start(root, recs, &extras, &kids, &counts)
        .ok_or_else(|| Error::new(ErrorKind::NotFound, "Ordner nicht in der MFT gefunden"))?;

    // Post-order: roll file sizes, counts and newest change up into directories.
    let mut files = vec![0u64; total];
    let mut visited = vec![false; total];
    let mut stack = vec![(start, 0usize)];
    visited[start as usize] = true;
    while let Some(&mut (dir, ref mut cursor)) = stack.last_mut() {
        let list = children(dir);
        if *cursor < list.len() {
            let link = list[*cursor];
            *cursor += 1;
            let rec = link_rec(&extras, link) as usize;
            if recs[rec].flags & DIR != 0 {
                if (link as usize) < total && !visited[rec] {
                    visited[rec] = true;
                    stack.push((rec as u32, 0));
                }
            } else {
                let (size, modified) = if (link as usize) < total { (recs[rec].size, recs[rec].modified) } else { (0, recs[rec].modified) };
                files[dir as usize] += 1;
                recs[dir as usize].size += size;
                recs[dir as usize].modified = recs[dir as usize].modified.max(modified);
            }
        } else {
            stack.pop();
            if let Some(&(parent, _)) = stack.last() {
                let (size, n, modified) = (recs[dir as usize].size, files[dir as usize], recs[dir as usize].modified);
                recs[parent as usize].size += size;
                files[parent as usize] += n;
                recs[parent as usize].modified = recs[parent as usize].modified.max(modified);
                progress.dirs.fetch_add(1, Relaxed);
            }
        }
    }

    // Breadth-first arena, children sorted by size, same layout as the directory walker.
    let start_rec = &recs[start as usize];
    let mut nodes = vec![Node {
        name: root.to_string_lossy().into(),
        size: start_rec.size,
        files: files[start as usize],
        modified: start_rec.modified,
        parent: NONE,
        first_child: NONE,
        child_count: 0,
        flags: DIR,
    }];
    let mut queue = VecDeque::from([(0u32, start)]);
    let mut queued = vec![false; total];
    queued[start as usize] = true;
    while let Some((id, dir)) = queue.pop_front() {
        let mut list: Vec<u32> = children(dir).to_vec();
        if list.is_empty() {
            continue;
        }
        list.sort_unstable_by_key(|&l| std::cmp::Reverse(if (l as usize) < total { recs[l as usize].size } else { 0 }));
        nodes[id as usize].first_child = nodes.len() as u32;
        nodes[id as usize].child_count = list.len() as u32;
        for link in list {
            let child_id = nodes.len() as u32;
            let is_extra = link as usize >= total;
            let rec = link_rec(&extras, link) as usize;
            let size = if is_extra { 0 } else { recs[rec].size };
            let name = if is_extra {
                std::mem::take(&mut extras[link as usize - total].2)
            } else {
                recs[rec].name.take().unwrap_or_default()
            };
            let r = &recs[rec];
            let is_dir = r.flags & DIR != 0;
            let mut flags = r.flags & DIR;
            if is_extra {
                flags |= HARDLINK;
            }
            if r.attrs & NOT_LOCAL != 0 {
                flags |= CLOUD;
            }
            nodes.push(Node {
                name,
                size,
                files: if is_dir { files[rec] } else { 1 },
                modified: r.modified,
                parent: id,
                first_child: NONE,
                child_count: 0,
                flags,
            });
            if is_dir && !queued[rec] {
                queued[rec] = true;
                queue.push_back((child_id, rec as u32));
            }
        }
    }
    Ok(Tree { nodes })
}

fn children_of<'a>(kids: &'a [u32], counts: &[u32], r: u32) -> &'a [u32] {
    &kids[counts[r as usize] as usize..counts[r as usize + 1] as usize]
}

/// Walks the path components below the drive root, case-insensitively.
fn find_start(root: &Path, recs: &[Rec], extras: &[Extra], kids: &[u32], counts: &[u32]) -> Option<u32> {
    let total = recs.len();
    let s = root.to_string_lossy();
    let mut cur = ROOT_RECORD;
    for part in s.get(2..)?.split(['\\', '/']).filter(|p| !p.is_empty()) {
        let want = part.to_lowercase();
        cur = children_of(kids, counts, cur).iter().copied().find(|&l| {
            let name = if (l as usize) < total { recs[l as usize].name.as_deref() } else { Some(&*extras[l as usize - total].2) };
            (l as usize) < total && recs[l as usize].flags & DIR != 0 && name.is_some_and(|n| n.to_lowercase() == want)
        })?;
    }
    Some(cur)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_data_runs_with_negative_delta() {
        // 0x20 clusters at LCN 0x14000, then 0x10 clusters 256 clusters earlier, then a sparse run.
        let runs = data_runs(&[0x31, 0x20, 0x00, 0x40, 0x01, 0x21, 0x10, 0x00, 0xFF, 0x01, 0x05, 0x00]);
        assert_eq!(runs, vec![(Some(0x14000), 0x20), (Some(0x14000 - 256), 0x10), (None, 5)]);
    }

    #[test]
    fn fixups_restore_sector_tails_and_reject_torn_records() {
        let mut rec = vec![0u8; 1024];
        rec[0..4].copy_from_slice(b"FILE");
        rec[4..6].copy_from_slice(&48u16.to_le_bytes());
        rec[6..8].copy_from_slice(&3u16.to_le_bytes());
        rec[48..54].copy_from_slice(&[0xCD, 0xAB, 0x11, 0x22, 0x33, 0x44]);
        rec[510..512].copy_from_slice(&[0xCD, 0xAB]);
        rec[1022..1024].copy_from_slice(&[0xCD, 0xAB]);
        let mut torn = rec.clone();
        assert!(apply_fixups(&mut rec));
        assert_eq!(&rec[510..512], &[0x11, 0x22]);
        assert_eq!(&rec[1022..1024], &[0x33, 0x44]);
        torn[1022] = 0;
        assert!(!apply_fixups(&mut torn));
    }

    /// Needs an elevated terminal:
    /// cargo test --release mft_scan_drive -- --ignored --nocapture
    #[test]
    #[ignore]
    fn mft_scan_drive() {
        let root = std::env::var("SPACESCOUT_MFT_DRIVE").unwrap_or_else(|_| "C:\\".into());
        let progress = Progress::default();
        let started = std::time::Instant::now();
        println!("Starte MFT-Scan von {root} (Admin: {}) …", crate::sys::is_admin());
        let done = std::sync::atomic::AtomicBool::new(false);
        let tree = std::thread::scope(|s| {
            s.spawn(|| {
                while !done.load(Relaxed) {
                    std::thread::sleep(std::time::Duration::from_secs(2));
                    println!(
                        "  {:>5.1} s · Einträge {}/{} · {} Dateien · {:.1} GB · {}",
                        started.elapsed().as_secs_f64(),
                        progress.dirs_done.load(Relaxed),
                        progress.dirs_found.load(Relaxed),
                        progress.files.load(Relaxed),
                        progress.bytes.load(Relaxed) as f64 / (1u64 << 30) as f64,
                        progress.current.lock().map(|c| c.clone()).unwrap_or_default(),
                    );
                }
            });
            let result = scan(Path::new(&root), &progress);
            done.store(true, Relaxed);
            result
        })
        .unwrap_or_else(|e| panic!("MFT-Scan fehlgeschlagen: {e} (Terminal als Administrator gestartet?)"));
        let r = tree.get(Tree::ROOT);
        println!(
            "{root}: {:.1} s, {} Einträge, {} Dateien, {:.1} GB belegt laut Scan, {:?} GB laut Windows",
            started.elapsed().as_secs_f64(),
            tree.nodes.len(),
            r.files,
            r.size as f64 / (1u64 << 30) as f64,
            crate::sys::drive_used(Path::new(&root)).map(|b| b / (1 << 30)),
        );
        for c in tree.children(Tree::ROOT).take(15) {
            println!("  {:>10.2} GB  {}", tree.get(c).size as f64 / (1u64 << 30) as f64, tree.get(c).name);
        }
    }
}
