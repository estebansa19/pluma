//! Windows helpers: single instance, start with Windows, processes, G HUB and icons.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, INVALID_HANDLE_VALUE, POINT, WAIT_OBJECT_0};
use windows_sys::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
use windows_sys::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Memory::{CreateFileMappingW, MapViewOfFile, FILE_MAP_READ, PAGE_READONLY};
use windows_sys::Win32::System::Registry::{RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ};
use windows_sys::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, GetExitCodeProcess, OpenProcess, QueryFullProcessImageNameW,
    SetProcessWorkingSetSize, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};
use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
use windows_sys::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, FindWindowW, GetCursorPos, GetWindowThreadProcessId, IsIconic, MessageBoxW, PostMessageW, SetForegroundWindow,
    ShowWindow, HICON, ICONINFO, MB_ICONERROR, MB_OK, SW_HIDE, SW_RESTORE, WM_APP, WM_CLOSE,
};

/// Set at build time to run a development copy next to the installed one, with its own data.
const SUFFIX: &str = match option_env!("PLUMA_SUFFIX") {
    Some(s) => s,
    None => "",
};

/// Name for things that must not clash with another copy of Pluma (mutexes, windows, folders).
pub fn scoped(name: &str) -> String {
    format!("{name}{SUFFIX}")
}

const AGENT_CLASS: &str = "PlumaAgentWnd";
pub const UI_TITLE: &str = "Pluma";
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DETACHED_PROCESS: u32 = 0x0000_0008;

pub fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

/// Returns false if another instance already holds the mutex with that name.
pub fn single_instance(name: &str) -> bool {
    unsafe {
        let h = CreateMutexW(std::ptr::null(), 0, wide(&scoped(name)).as_ptr());
        if h.is_null() {
            return true;
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            CloseHandle(h);
            return false;
        }
        true // the handle stays open for the lifetime of the process
    }
}

fn modified(path: &std::path::Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Closes the open Pluma window if it belongs to an older executable than this one, so opening
/// a new version doesn't just bring the old one to the front. Returns whether it closed.
pub fn close_older_window() -> bool {
    unsafe {
        let hwnd = FindWindowW(std::ptr::null(), wide(&scoped(UI_TITLE)).as_ptr());
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, pid);
        if process.is_null() {
            return false;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let known = QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut len) != 0;
        let theirs = PathBuf::from(String::from_utf16_lossy(&buf[..len as usize]));
        let ours = std::env::current_exe().ok();
        // Checking the name too: any program could have a window called "Pluma".
        let is_pluma = known && theirs.file_name().is_some_and(|n| n.eq_ignore_ascii_case("Pluma.exe"));
        let older = is_pluma && modified(&theirs) < ours.and_then(|p| modified(&p));
        let closed = older && {
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
            WaitForSingleObject(process, 3000) == WAIT_OBJECT_0
        };
        CloseHandle(process);
        closed
    }
}

pub fn focus_ui_window() -> bool {
    unsafe {
        let hwnd = FindWindowW(std::ptr::null(), wide(&scoped(UI_TITLE)).as_ptr());
        if hwnd.is_null() {
            return false;
        }
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        }
        SetForegroundWindow(hwnd);
        true
    }
}

pub fn agent_class() -> Vec<u16> {
    wide(&scoped(AGENT_CLASS))
}

pub fn agent_running() -> bool {
    unsafe { !FindWindowW(agent_class().as_ptr(), std::ptr::null()).is_null() }
}

/// Message that asks the agent to let go of the dongle (wParam 1) or look for it again (0).
pub const WM_AGENT_HOLD: u32 = WM_APP + 4;

pub fn hold_agent(hold: bool) {
    unsafe {
        let hwnd = FindWindowW(agent_class().as_ptr(), std::ptr::null());
        if !hwnd.is_null() {
            PostMessageW(hwnd, WM_AGENT_HOLD, hold as usize, 0);
        }
    }
}

pub fn close_agent() {
    unsafe {
        let hwnd = FindWindowW(agent_class().as_ptr(), std::ptr::null());
        if !hwnd.is_null() {
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
        }
    }
}

/// Fixed folder for the copy that runs in the background and starts with Windows.
pub fn install_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Programs")
        .join(scoped("Pluma"))
}

/// Stable path of the executable: if Pluma was opened from somewhere else (Downloads, a build
/// folder…), it's copied to `install_dir()` so starting with Windows doesn't break.
pub fn stable_exe() -> std::io::Result<PathBuf> {
    let cur = std::env::current_exe()?;
    let dst = install_dir().join("Pluma.exe");
    let same = match (cur.canonicalize(), dst.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if same {
        return Ok(dst);
    }
    let up_to_date = match (std::fs::read(&cur), std::fs::read(&dst)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if !up_to_date {
        std::fs::create_dir_all(install_dir())?;
        // The installed agent might be using the file: close it before replacing it. Its window
        // goes away slightly before the process does, so the copy may need a few tries.
        close_agent();
        let mut tries_left = 30;
        while let Err(e) = std::fs::copy(&cur, &dst) {
            if tries_left == 0 {
                return Err(e);
            }
            tries_left -= 1;
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    Ok(dst)
}

/// If the background copy is older than this executable, replaces it and restarts the agent.
/// Without this, opening a newly downloaded Pluma would leave the old agent running.
pub fn update_installed() {
    let cur = std::env::current_exe().ok().and_then(|p| modified(&p));
    let Some(installed) = modified(&install_dir().join("Pluma.exe")) else { return };
    if cur.is_some_and(|c| c > installed) && (agent_running() || autostart_enabled()) {
        crate::log::write(&format!("updating the background copy to {}: {:?}", env!("CARGO_PKG_VERSION"), spawn_agent()));
    }
}

pub fn spawn_agent() -> std::io::Result<()> {
    Command::new(stable_exe()?)
        .arg("--tray")
        .creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW)
        .spawn()
        .map(|_| ())
}

pub fn spawn_ui() -> std::io::Result<()> {
    Command::new(std::env::current_exe()?).creation_flags(DETACHED_PROCESS).spawn().map(|_| ())
}

/// Gives back to Windows the memory pages the process isn't using
/// (the agent spends almost all of its time waiting).
pub fn trim_memory() {
    unsafe {
        SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

pub fn set_autostart(on: bool) -> bool {
    let key = wide(RUN_KEY);
    let name = wide(&scoped("Pluma"));
    unsafe {
        if on {
            let Ok(exe) = stable_exe().map(|p| p.display().to_string()) else { return false };
            let cmd = wide(&format!("\"{exe}\" --tray"));
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                REG_SZ,
                cmd.as_ptr() as *const _,
                (cmd.len() * 2) as u32,
            ) == 0
        } else {
            let r = RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr());
            r == 0 || r == ERROR_FILE_NOT_FOUND
        }
    }
}

pub fn autostart_enabled() -> bool {
    let key = wide(RUN_KEY);
    let name = wide(&scoped("Pluma"));
    let mut size: u32 = 0;
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        ) == 0
    }
}

const GHUB_PROCS: [&str; 3] = ["lghub_agent.exe", "lghub_system_tray.exe", "lghub.exe"];

/// Are there G HUB processes that talk to the mouse?
pub fn ghub_running() -> bool {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut found = false;
        let mut ok = Process32FirstW(snap, &mut e);
        while ok != 0 {
            let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            let name = String::from_utf16_lossy(&e.szExeFile[..len]).to_ascii_lowercase();
            if GHUB_PROCS.contains(&name.as_str()) {
                found = true;
                break;
            }
            ok = Process32NextW(snap, &mut e);
        }
        CloseHandle(snap);
        found
    }
}

pub fn kill_ghub() {
    let mut cmd = Command::new("taskkill");
    cmd.arg("/F");
    for p in GHUB_PROCS {
        cmd.args(["/IM", p]);
    }
    let _ = cmd.creation_flags(CREATE_NO_WINDOW).output();
}

/// Restarts a USB device through `pnputil`, elevated (Windows shows its permission prompt).
pub fn restart_usb_device(instance_id: &str) -> Result<(), String> {
    // It ends up in an elevated command line: accept only what an instance ID can contain.
    if !instance_id.chars().all(|c| c.is_ascii_alphanumeric() || r"\&_.-".contains(c)) {
        return Err(format!("Unexpected device ID: {instance_id}"));
    }
    let system = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
    let (verb, file) = (wide("runas"), wide(&format!(r"{system}\System32\pnputil.exe")));
    let args = wide(&format!("/restart-device \"{instance_id}\""));
    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.lpParameters = args.as_ptr();
        info.nShow = SW_HIDE;
        if ShellExecuteExW(&mut info) == 0 {
            return Err("Windows didn't get permission to restart the dongle.".into());
        }
        let finished = WaitForSingleObject(info.hProcess, 20_000) == WAIT_OBJECT_0;
        let mut code = u32::MAX;
        GetExitCodeProcess(info.hProcess, &mut code);
        CloseHandle(info.hProcess);
        match code {
            0 if finished => Ok(()),
            _ => Err(format!("Windows couldn't restart the dongle (code {code}). Unplug it and plug it back in.")),
        }
    }
}

pub fn attach_parent_console() {
    unsafe {
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

pub fn set_dpi_aware() {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

pub fn cursor_pos() -> Option<(i32, i32)> {
    let mut p = POINT { x: 0, y: 0 };
    unsafe { (GetCursorPos(&mut p) != 0).then_some((p.x, p.y)) }
}

pub fn error_box(text: &str) {
    unsafe {
        MessageBoxW(std::ptr::null_mut(), wide(text).as_ptr(), wide("Pluma").as_ptr(), MB_OK | MB_ICONERROR);
    }
}

pub fn open_folder(path: &std::path::Path) {
    let _ = std::fs::create_dir_all(path);
    let _ = Command::new("explorer").arg(path).spawn();
}

/// Maps a file read-only for the rest of the process. Unlike reading it, its pages are shared
/// with every other program using the file and don't count as our own memory.
pub fn map_file(path: &str) -> Option<&'static [u8]> {
    let file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len() as usize;
    unsafe {
        let mapping = CreateFileMappingW(file.as_raw_handle(), std::ptr::null(), PAGE_READONLY, 0, 0, std::ptr::null());
        if mapping.is_null() {
            return None;
        }
        let view = MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0).Value as *const u8;
        CloseHandle(mapping); // the view keeps the mapping alive
        // SAFETY: the view is never unmapped, and Windows doesn't let anyone write or truncate
        // a file while it's mapped.
        (!view.is_null()).then(|| std::slice::from_raw_parts(view, len))
    }
}

// ---------- icon ----------

pub use crate::icon::icon_rgba;

pub fn hicon_from_rgba(rgba: &[u8], size: i32) -> HICON {
    let mut bgra = rgba.to_vec();
    for px in bgra.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    let mask_bits = vec![0u8; (((size + 15) / 16) * 2 * size) as usize];
    unsafe {
        let color = CreateBitmap(size, size, 1, 32, bgra.as_ptr() as *const _);
        let mask = CreateBitmap(size, size, 1, 1, mask_bits.as_ptr() as *const _);
        let info = ICONINFO { fIcon: 1, xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
        let icon = CreateIconIndirect(&info);
        DeleteObject(color);
        DeleteObject(mask);
        icon
    }
}
