use crate::update;
use std::io;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives};
use windows_sys::Win32::System::Threading::{CREATE_NEW_CONSOLE, GetCurrentThread, SetThreadPriority};
use windows_sys::Win32::UI::Shell::{IsUserAnAdmin, ShellExecuteW};

const DRIVE_REMOVABLE: u32 = 2;
const DRIVE_FIXED: u32 = 3;
const DRIVE_REMOTE: u32 = 4;
const SW_SHOWNORMAL: i32 = 1;
/// Lowers CPU *and* disk I/O priority of the calling thread.
const THREAD_MODE_BACKGROUND_BEGIN: i32 = 0x0001_0000;

pub struct Drive {
    pub root: String,
    pub total: u64,
    pub free: u64,
}

impl Drive {
    pub fn used(&self) -> u64 {
        self.total.saturating_sub(self.free)
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn drives() -> Vec<Drive> {
    let mask = unsafe { GetLogicalDrives() };
    (0..26u8)
        .filter(|i| mask & (1 << i) != 0)
        .filter_map(|i| {
            let root = format!("{}:\\", (b'A' + i) as char);
            let w = wide(&root);
            let kind = unsafe { GetDriveTypeW(w.as_ptr()) };
            if !matches!(kind, DRIVE_REMOVABLE | DRIVE_FIXED | DRIVE_REMOTE) {
                return None;
            }
            let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
            let ok = unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut avail, &mut total, &mut free) };
            (ok != 0).then_some(Drive { root, total, free })
        })
        .collect()
}

pub fn drive_used(path: &Path) -> Option<u64> {
    let s = path.to_string_lossy();
    // Only a whole drive (e.g. "C:\") maps cleanly onto the drive's used space.
    if s.len() > 3 {
        return None;
    }
    drives().into_iter().find(|d| d.root.eq_ignore_ascii_case(&s)).map(|d| d.used())
}

pub fn is_admin() -> bool {
    unsafe { IsUserAnAdmin() != 0 }
}

/// Marks an instance started by [`restart_as_admin`], so that it never asks again. Without
/// it, a system that grants "runas" without real admin rights would restart us forever.
const ELEVATED_FLAG: &str = "--elevated";

pub fn was_restarted() -> bool {
    std::env::args_os().any(|a| a == ELEVATED_FLAG)
}

/// The folder to scan given on the command line.
pub fn start_folder() -> Option<PathBuf> {
    std::env::args_os().skip(1).find(|a| !a.to_string_lossy().starts_with("--")).map(PathBuf::from)
}

fn restart_params(folder: Option<&Path>) -> String {
    let Some(folder) = folder else { return ELEVATED_FLAG.to_string() };
    let folder = folder.to_string_lossy();
    // A backslash before the closing quote would escape it ("C:\"), so trailing ones are doubled.
    let trailing = folder.len() - folder.trim_end_matches('\\').len();
    format!("{ELEVATED_FLAG} \"{folder}{}\"", "\\".repeat(trailing))
}

/// Starts a new elevated instance. Returns false if the user declined the UAC prompt.
pub fn restart_as_admin() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    let exe = wide(&exe.to_string_lossy());
    let verb = wide("runas");
    // Elevated processes start in System32, so a relative folder must be resolved here.
    let folder = start_folder().map(|f| std::path::absolute(&f).unwrap_or(f));
    let mut params = restart_params(folder.as_deref());
    if update::is_disabled() {
        params = format!("{} {params}", update::NO_UPDATE_FLAG);
    }
    let params = wide(&params);
    let h = unsafe { ShellExecuteW(null_mut(), verb.as_ptr(), exe.as_ptr(), params.as_ptr(), null(), SW_SHOWNORMAL) };
    h as isize > 32
}

pub fn show_in_explorer(path: &Path) {
    let _ = Command::new("explorer")
        .raw_arg(format!("/select,\"{}\"", path.display()))
        .spawn();
}

/// Opens a folder, or a file with its default app. Goes through Explorer so that the
/// target does not inherit our admin rights.
pub fn open(path: &Path) {
    let _ = Command::new("explorer").raw_arg(format!("\"{}\"", path.display())).spawn();
}

/// Unlike [`open`], the terminal runs with the same rights as this app.
pub fn open_terminal(dir: &Path) -> io::Result<()> {
    Command::new("powershell.exe")
        .arg("-NoExit")
        .current_dir(dir)
        .creation_flags(CREATE_NEW_CONSOLE)
        .spawn()
        .map(drop)
}

/// Keeps long file operations from making the rest of the PC sluggish.
pub fn background_priority() {
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_keeps_the_folder_argument() {
        assert_eq!(restart_params(None), "--elevated");
        assert_eq!(restart_params(Some(Path::new(r"C:\My Files"))), r#"--elevated "C:\My Files""#);
        assert_eq!(restart_params(Some(Path::new(r"C:\"))), r#"--elevated "C:\\""#);
    }
}
