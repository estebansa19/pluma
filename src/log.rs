//! Minimal log at %APPDATA%\Pluma\pluma.log (trims itself; never grows past ~64 KB).

use crate::config::Config;
use std::io::Write;
use windows_sys::Win32::Foundation::SYSTEMTIME;
use windows_sys::Win32::System::SystemInformation::GetLocalTime;

const MAX: u64 = 64 * 1024;

pub fn write(msg: &str) {
    let path = Config::dir().join("pluma.log");
    let _ = std::fs::create_dir_all(Config::dir());
    if std::fs::metadata(&path).map_or(false, |m| m.len() > MAX) {
        // Keep the second half.
        if let Ok(old) = std::fs::read(&path) {
            let keep = &old[old.len() / 2..];
            let start = keep.iter().position(|&b| b == b'\n').map_or(0, |i| i + 1);
            let _ = std::fs::write(&path, &keep[start..]);
        }
    }
    let mut now = unsafe { std::mem::zeroed::<SYSTEMTIME>() };
    unsafe { GetLocalTime(&mut now) };
    let who = if std::env::args().any(|a| a == "--tray") { "agent" } else { "window" };
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(
            f,
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02} [{who}] {msg}",
            now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute, now.wSecond
        );
    }
}
