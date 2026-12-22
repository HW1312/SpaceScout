//! Hibernation (hiberfil.sys) status and switching via powercfg.

use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Exit code we use when the UAC prompt was declined.
const ERROR_CANCELLED: i32 = 1223;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Mode {
    Off,
    /// Smaller file; keeps Fast Startup but drops real hibernation.
    Reduced,
    Full,
}

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Mode::Off => "Aus",
            Mode::Reduced => "Reduziert (nur Schnellstart)",
            Mode::Full => "Voll (Ruhezustand + Schnellstart)",
        }
    }

    fn command(self) -> &'static str {
        match self {
            Mode::Off => "powercfg /h off",
            Mode::Reduced => "powercfg /h on && powercfg /h /type reduced",
            Mode::Full => "powercfg /h on && powercfg /h /type full",
        }
    }

    /// What the confirmation dialog tells the user before switching.
    pub fn consequences(self) -> &'static [&'static str] {
        match self {
            Mode::Off => &[
                "✔ hiberfil.sys wird gelöscht, der Platz ist sofort frei.",
                "✔ „Energie sparen“ (Sleep) funktioniert weiterhin.",
                "✖ Ruhezustand verschwindet aus dem Startmenü.",
                "✖ Schnellstart ist aus – Hochfahren kann ein paar Sekunden länger dauern.",
            ],
            Mode::Reduced => &[
                "✔ hiberfil.sys wird etwa halb so groß.",
                "✔ Schnellstart bleibt erhalten, „Energie sparen“ auch.",
                "✖ Der echte Ruhezustand ist nicht mehr verfügbar.",
            ],
            Mode::Full => &[
                "✔ Ruhezustand und Schnellstart sind wieder verfügbar.",
                "✖ hiberfil.sys belegt wieder ca. 40 % deines Arbeitsspeichers auf der SSD.",
            ],
        }
    }
}

pub fn hiberfil_path() -> PathBuf {
    let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    PathBuf::from(format!("{drive}\\hiberfil.sys"))
}

pub fn system_drive() -> String {
    std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into())
}

/// Read from the directory entry: opening hiberfil.sys itself is denied without admin rights.
pub fn hiberfil_size() -> Option<u64> {
    let path: Vec<u16> = hiberfil_path().as_os_str().encode_wide().chain(Some(0)).collect();
    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    let handle = unsafe { FindFirstFileW(path.as_ptr(), &mut data) };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    unsafe { FindClose(handle) };
    Some(((data.nFileSizeHigh as u64) << 32) | data.nFileSizeLow as u64)
}

pub fn total_ram() -> u64 {
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut m) } != 0 { m.ullTotalPhys } else { 0 }
}

/// A full hibernation file is ~40 % of RAM, a reduced one ~20 %.
pub fn current() -> Mode {
    match hiberfil_size() {
        None | Some(0) => Mode::Off,
        Some(size) => {
            let ram = total_ram();
            if ram > 0 && (size as f64) < ram as f64 * 0.3 { Mode::Reduced } else { Mode::Full }
        }
    }
}

/// Runs powercfg (elevated via UAC when needed) and verifies the result. Blocks; call off the UI thread.
pub fn apply(mode: Mode, is_admin: bool) -> Result<Mode, String> {
    let cmdline = mode.command();
    let output = if is_admin {
        Command::new("cmd").args(["/C", cmdline]).creation_flags(CREATE_NO_WINDOW).output()
    } else {
        let script = format!(
            "try {{ $p = Start-Process -FilePath cmd -ArgumentList '/C {cmdline}' -Verb RunAs \
             -WindowStyle Hidden -Wait -PassThru -ErrorAction Stop; exit $p.ExitCode }} \
             catch {{ exit {ERROR_CANCELLED} }}"
        );
        Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
    }
    .map_err(|e| format!("powercfg konnte nicht gestartet werden: {e}"))?;

    if output.status.code() == Some(ERROR_CANCELLED) {
        return Err("Admin-Bestätigung wurde abgelehnt – nichts geändert.".into());
    }
    // Windows resizes or deletes the file right away, but give it a moment.
    for _ in 0..10 {
        if current() == mode {
            return Ok(mode);
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    let detail = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Err(if detail.is_empty() {
        format!("Änderung nicht bestätigt (aktuell: {}).", current().label())
    } else {
        format!("powercfg: {detail}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read-only: only inspects hiberfil.sys and RAM size.
    #[test]
    fn detects_current_mode() {
        let ram = total_ram();
        assert!(ram > 0);
        println!(
            "RAM {} GB, hiberfil.sys {:?} GB -> {:?}",
            ram >> 30,
            hiberfil_size().map(|s| s >> 30),
            current()
        );
    }
}
