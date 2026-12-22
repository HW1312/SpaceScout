//! Automatic updates from GitHub releases.
//!
//! The newest release is downloaded next to the running exe. A running exe cannot replace
//! itself, so a small batch script waits for this process to end, swaps the files and starts
//! the new version, which then removes whatever the script left behind.

use eframe::egui;
use sha2::{Digest, Sha256};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

pub const REPO_URL: &str = "https://github.com/HW1312/SpaceScout";
const ASSET: &str = "SpaceScout.exe";
const CHECK_INTERVAL: Duration = Duration::from_secs(4 * 3600);
const MAX_DOWNLOAD: u64 = 200 << 20;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Followed by the version the batch script was supposed to install.
const UPDATED_FLAG: &str = "--updated=";
pub const NO_UPDATE_FLAG: &str = "--no-update";

const PART: &str = "spacescout-update.part";
const NEW: &str = "spacescout-update.exe";
const OLD: &str = "spacescout-old.exe";
const SCRIPT: &str = "spacescout-update.bat";

/// Runs in the exe's folder. Everything variable comes in through the environment, so paths
/// with umlauts, spaces or percent signs need no escaping. The old exe is renamed first and
/// only deleted once the new one is in place, so a failure never leaves the user without one.
const BATCH: &str = r#"@echo off
setlocal
set N=0
:wait
"%SystemRoot%\System32\tasklist.exe" /FI "PID eq %SPACESCOUT_PID%" /NH 2>nul | "%SystemRoot%\System32\find.exe" "%SPACESCOUT_PID%" >nul
if errorlevel 1 goto swap
set /a N+=1
if %N% geq 30 goto swap
"%SystemRoot%\System32\ping.exe" -n 2 127.0.0.1 >nul
goto wait
:swap
if not exist "spacescout-update.exe" goto launch
del /f /q "spacescout-old.exe" >nul 2>&1
move /y "%SPACESCOUT_EXE%" "spacescout-old.exe" >nul 2>&1
if errorlevel 1 goto launch
move /y "spacescout-update.exe" "%SPACESCOUT_EXE%" >nul 2>&1
if errorlevel 1 goto restore
del /f /q "spacescout-old.exe" >nul 2>&1
goto launch
:restore
move /y "spacescout-old.exe" "%SPACESCOUT_EXE%" >nul 2>&1
:launch
if "%SPACESCOUT_LAUNCH%"=="1" start "" "%SPACESCOUT_EXE%" --elevated --updated=%SPACESCOUT_VERSION%
(goto) 2>nul & del "%~f0"
"#;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Version(u32, u32, u32);

impl Version {
    pub fn current() -> Self {
        Self::parse(env!("CARGO_PKG_VERSION")).expect("package version")
    }

    fn parse(s: &str) -> Option<Self> {
        let mut parts = s.trim().trim_start_matches('v').split('.').map(|p| p.parse().ok());
        let v = Version(parts.next()??, parts.next()??, parts.next()??);
        parts.next().is_none().then_some(v)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

#[derive(Clone, PartialEq, Debug)]
pub enum State {
    /// Turned off, or a development build.
    Off,
    Checking,
    UpToDate,
    Downloading(Version),
    Ready(Version),
    Failed(String),
}

pub struct Updater {
    state: Arc<Mutex<State>>,
    installing: bool,
}

impl Updater {
    pub fn start(ctx: egui::Context) -> Self {
        let off = cfg!(debug_assertions) || is_disabled();
        let state = Arc::new(Mutex::new(if off { State::Off } else { State::Checking }));
        if !off {
            let state = state.clone();
            std::thread::spawn(move || {
                let set = |s| {
                    *state.lock().unwrap() = s;
                    ctx.request_repaint();
                };
                if let Ok((dir, _)) = exe_location() {
                    clean_up(&dir);
                }
                loop {
                    match check_and_download(&set) {
                        Ok(Some(v)) => return set(State::Ready(v)),
                        Ok(None) => set(State::UpToDate),
                        Err(e) => set(State::Failed(e.to_string())),
                    }
                    std::thread::sleep(CHECK_INTERVAL);
                }
            });
        }
        Updater { state, installing: false }
    }

    pub fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    /// Starts the batch script if an update is ready. The caller has to exit when this returns true.
    pub fn install(&mut self, relaunch: bool) -> bool {
        let State::Ready(version) = self.state() else { return false };
        if self.installing {
            return false;
        }
        let result = exe_location().and_then(|(dir, exe)| run_script(&dir, &exe, std::process::id(), version, relaunch));
        match result {
            Ok(()) => self.installing = true,
            Err(e) => *self.state.lock().unwrap() = State::Failed(e.to_string()),
        }
        self.installing
    }
}

pub fn is_disabled() -> bool {
    std::env::args_os().any(|a| a == NO_UPDATE_FLAG)
}

/// The version an update was supposed to install, if this start comes from the batch script.
pub fn updated_to() -> Option<Version> {
    std::env::args().find_map(|a| Version::parse(a.strip_prefix(UPDATED_FLAG)?))
}

fn exe_location() -> io::Result<(PathBuf, PathBuf)> {
    let exe = std::env::current_exe()?;
    let dir = exe.parent().ok_or_else(|| io::Error::other("Programmordner nicht gefunden"))?;
    Ok((dir.to_path_buf(), exe))
}

fn clean_up(dir: &Path) {
    for name in [PART, NEW, OLD, SCRIPT] {
        // The old exe stays locked for a moment while its process ends.
        for _ in 0..10 {
            match fs::remove_file(dir.join(name)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => std::thread::sleep(Duration::from_millis(300)),
                _ => break,
            }
        }
    }
}

fn run_script(dir: &Path, exe: &Path, pid: u32, version: Version, relaunch: bool) -> io::Result<()> {
    fs::write(dir.join(SCRIPT), BATCH.replace('\n', "\r\n"))?;
    Command::new("cmd")
        .args(["/D", "/C", &format!(".\\{SCRIPT}")])
        .current_dir(dir)
        .env("SPACESCOUT_EXE", exe)
        .env("SPACESCOUT_PID", pid.to_string())
        .env("SPACESCOUT_VERSION", version.to_string())
        .env("SPACESCOUT_LAUNCH", if relaunch { "1" } else { "0" })
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map(drop)
}

fn check_and_download(set: &impl Fn(State)) -> io::Result<Option<Version>> {
    let agent = agent();
    let Some(latest) = latest_version(&agent)? else { return Ok(None) };
    // Without the second check, an update that cannot be installed would restart the app forever.
    if latest <= Version::current() || updated_to() == Some(latest) {
        return Ok(None);
    }
    set(State::Downloading(latest));
    let (dir, _) = exe_location()?;
    let base = format!("{REPO_URL}/releases/download/v{latest}/{ASSET}");
    let expected = agent.get(format!("{base}.sha256")).call().map_err(io::Error::other)?;
    let expected = expected.into_body().read_to_string().map_err(io::Error::other)?;
    let body = agent.get(&base).call().map_err(io::Error::other)?.into_body();
    save_verified(body.into_with_config().limit(MAX_DOWNLOAD).reader(), &expected, &dir)?;
    Ok(Some(latest))
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_global(Some(Duration::from_secs(600)))
        // Windows' own TLS and certificates, so company proxies work too.
        .tls_config(TlsConfig::builder().provider(TlsProvider::NativeTls).root_certs(RootCerts::PlatformVerifier).build())
        .user_agent(concat!("SpaceScout/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

/// Reads the redirect of `/releases/latest` instead of calling the GitHub API, which only
/// allows 60 requests per hour for everyone behind the same IP address.
fn latest_version(agent: &ureq::Agent) -> io::Result<Option<Version>> {
    let response = agent
        .get(format!("{REPO_URL}/releases/latest"))
        .config()
        .max_redirects(0)
        .max_redirects_will_error(false)
        .build()
        .call()
        .map_err(io::Error::other)?;
    let target = response.headers().get("location").and_then(|l| l.to_str().ok()).unwrap_or_default();
    Ok(target.rsplit_once("/releases/tag/").and_then(|(_, tag)| Version::parse(tag)))
}

/// Writes the download to a side file and only gives it its final name if the checksum matches.
fn save_verified(mut from: impl Read, expected_sha256: &str, dir: &Path) -> io::Result<()> {
    let part = dir.join(PART);
    let mut file = File::create(&part)?;
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; 64 << 10];
    loop {
        let n = from.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        file.write_all(&buf[..n])?;
    }
    file.sync_all()?;
    drop(file);
    let actual: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    let expected = expected_sha256.split_whitespace().next().unwrap_or_default();
    if !actual.eq_ignore_ascii_case(expected) {
        let _ = fs::remove_file(&part);
        return Err(io::Error::other("Prüfsumme des Downloads stimmt nicht"));
    }
    fs::rename(&part, dir.join(NEW))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("spacescout-upd {name} ü%1 & (1)-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn wait_until(what: &str, f: impl Fn() -> bool) {
        let start = Instant::now();
        while !f() {
            assert!(start.elapsed() < Duration::from_secs(20), "timeout: {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn versions_compare_by_number() {
        let v = |s| Version::parse(s).unwrap();
        assert!(v("v0.10.0") > v("0.9.9"));
        assert_eq!(v("v1.2.3").to_string(), "1.2.3");
        for bad in ["", "v1.2", "1.2.3.4", "1.2.x", "../1.2.3"] {
            assert_eq!(Version::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn download_with_wrong_checksum_is_rejected() {
        let dir = temp("sum");
        assert!(save_verified(&b"abc"[..], "00", &dir).is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        let sum = "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD  SpaceScout.exe\n";
        save_verified(&b"abc"[..], sum, &dir).unwrap();
        assert_eq!(fs::read(dir.join(NEW)).unwrap(), b"abc");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The script has to wait for the process, swap the files and remove itself.
    #[test]
    fn script_swaps_the_exe_after_the_process_ended() {
        let dir = temp("swap");
        let exe = dir.join("Space Scout (1).exe");
        fs::write(&exe, b"old").unwrap();
        fs::write(dir.join(NEW), b"new").unwrap();
        let mut running = Command::new("ping").args(["-n", "30", "127.0.0.1"]).creation_flags(CREATE_NO_WINDOW).spawn().unwrap();
        run_script(&dir, &exe, running.id(), Version(9, 9, 9), false).unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(fs::read(&exe).unwrap(), b"old", "swapped while the app was still running");

        running.kill().unwrap();
        running.wait().unwrap();
        wait_until("script finished", || !dir.join(SCRIPT).exists());
        assert_eq!(fs::read(&exe).unwrap(), b"new");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "leftovers");
        wait_until("folder released", || fs::remove_dir_all(&dir).is_ok());
    }
}
