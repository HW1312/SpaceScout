//! Notices files that disappear or get renamed outside of SpaceScout, e.g. in Explorer.

use eframe::egui;
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ACTION_REMOVED, FILE_ACTION_RENAMED_NEW_NAME, FILE_ACTION_RENAMED_OLD_NAME, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, ReadDirectoryChangesW,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

/// Collecting for a moment turns thousands of events into one update, and lets programs that
/// save by replacing a file finish before we look whether it still exists.
const COLLECT: Duration = Duration::from_millis(500);
const BUFFER_BYTES: usize = 256 << 10;

enum Event {
    Removed(PathBuf),
    Renamed(PathBuf, PathBuf),
    /// Too much happened at once and Windows dropped events.
    Overflow,
}

/// All paths are relative to the watched folder.
#[derive(Default, Debug)]
pub struct Batch {
    pub renamed: Vec<(PathBuf, PathBuf)>,
    /// Only the topmost folder when a whole tree is gone.
    pub gone: Vec<PathBuf>,
    pub overflow: bool,
}

pub struct Watcher {
    root: PathBuf,
    dir: Arc<File>,
    stop: Arc<AtomicBool>,
    reader: JoinHandle<()>,
    batches: mpsc::Receiver<Batch>,
    batch_tx: mpsc::Sender<Batch>,
    ctx: egui::Context,
}

impl Watcher {
    /// `None` if the folder cannot be watched.
    pub fn start(root: &Path, ctx: egui::Context) -> Option<Self> {
        let dir = OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED)
            .open(root)
            .ok()?;
        let (dir, stop) = (Arc::new(dir), Arc::new(AtomicBool::new(false)));
        let (tx, rx) = mpsc::channel();
        let (batch_tx, batches) = mpsc::channel();
        let (armed_tx, armed) = mpsc::channel();
        let reader = {
            let (dir, stop) = (dir.clone(), stop.clone());
            std::thread::spawn(move || read_events(&dir, &stop, &tx, armed_tx))
        };
        // From here on Windows records every change. Fails if the drive does not support it.
        armed.recv().ok()?;
        let (out, base, repaint) = (batch_tx.clone(), root.to_path_buf(), ctx.clone());
        std::thread::spawn(move || {
            while let Ok(first) = rx.recv() {
                std::thread::sleep(COLLECT);
                let batch = collect(&base, std::iter::once(first).chain(rx.try_iter()));
                if batch.gone.is_empty() && batch.renamed.is_empty() && !batch.overflow {
                    continue;
                }
                if out.send(batch).is_err() {
                    return;
                }
                repaint.request_repaint();
            }
        });
        Some(Watcher { root: root.to_path_buf(), dir, stop, reader, batches, batch_tx, ctx })
    }

    pub fn poll(&self) -> Option<Batch> {
        self.batches.try_recv().ok()
    }

    /// Checks in the background which of these paths are gone; the answer arrives via [`poll`](Self::poll).
    pub fn check(&self, paths: Vec<PathBuf>) {
        let (root, out, ctx) = (self.root.clone(), self.batch_tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let _ = out.send(collect(&root, paths.into_iter().map(Event::Removed)));
            ctx.request_repaint();
        });
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        // Repeated, because the reader may just be between two calls.
        for _ in 0..50 {
            if self.reader.is_finished() {
                break;
            }
            unsafe { CancelIoEx(self.dir.as_raw_handle(), null()) };
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

fn collect(root: &Path, events: impl Iterator<Item = Event>) -> Batch {
    let mut batch = Batch::default();
    let mut removed = BTreeSet::new();
    for e in events {
        match e {
            Event::Removed(p) => {
                removed.insert(p);
            }
            Event::Renamed(old, new) => batch.renamed.push((old, new)),
            Event::Overflow => batch.overflow = true,
        }
    }
    // Sorted, so a folder comes right before its contents.
    for p in removed {
        if batch.gone.last().is_some_and(|top| p.starts_with(top)) {
            continue;
        }
        if matches!(fs::symlink_metadata(root.join(&p)), Err(e) if e.kind() == ErrorKind::NotFound) {
            batch.gone.push(p);
        }
    }
    batch
}

fn read_events(dir: &File, stop: &AtomicBool, tx: &mpsc::Sender<Event>, armed: mpsc::Sender<()>) {
    let mut buf = vec![0u32; BUFFER_BYTES / 4]; // u32 for the required alignment
    let mut old_name = None;
    while !stop.load(Relaxed) {
        let mut len = 0u32;
        let mut io: OVERLAPPED = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            ReadDirectoryChangesW(
                dir.as_raw_handle(),
                buf.as_mut_ptr().cast(),
                BUFFER_BYTES as u32,
                1,
                FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME,
                null_mut(),
                &mut io,
                None,
            )
        };
        if ok == 0 {
            return;
        }
        let _ = armed.send(());
        // `buf` and `io` belong to Windows until this returns.
        if unsafe { GetOverlappedResult(dir.as_raw_handle(), &io, &mut len, 1) } == 0 {
            return;
        }
        if len == 0 {
            if tx.send(Event::Overflow).is_err() {
                return;
            }
            continue;
        }
        let bytes: Vec<u8> = buf[..(len as usize).div_ceil(4)].iter().flat_map(|w| w.to_ne_bytes()).collect();
        for (action, path) in parse(&bytes) {
            let event = match action {
                FILE_ACTION_REMOVED => Event::Removed(path),
                FILE_ACTION_RENAMED_OLD_NAME => {
                    old_name = Some(path);
                    continue;
                }
                FILE_ACTION_RENAMED_NEW_NAME => match old_name.take() {
                    Some(old) => Event::Renamed(old, path),
                    None => continue,
                },
                _ => continue,
            };
            if tx.send(event).is_err() {
                return;
            }
        }
    }
}

/// Decodes a list of FILE_NOTIFY_INFORMATION records.
fn parse(mut b: &[u8]) -> Vec<(u32, PathBuf)> {
    let u32_at = |b: &[u8], o: usize| b.get(o..o + 4).map(|x| u32::from_le_bytes(x.try_into().unwrap()));
    let mut out = Vec::new();
    while let (Some(next), Some(action), Some(len)) = (u32_at(b, 0), u32_at(b, 4), u32_at(b, 8)) {
        let Some(name) = b.get(12..12 + len as usize) else { break };
        let name: Vec<u16> = name.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        out.push((action, PathBuf::from(String::from_utf16_lossy(&name))));
        if next == 0 {
            break;
        }
        b = b.get(next as usize..).unwrap_or_default();
    }
    out
}
