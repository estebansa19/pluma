//! `Pluma --tray`: minimal system tray agent (no graphics engine, a few MB at most).
//!
//! - Shows the battery level in the tooltip.
//! - Follows the dongle and the cable as they're plugged in and out, and logs it.
//! - Warns when the battery is low or the dongle stops answering.
//! - When the mouse wakes up (receiver notification, 0x1D4B event, the cursor moves after
//!   being still for a while, or Windows resumes from sleep) it verifies and reapplies the
//!   settings: in software mode it sets the DPI again; in onboard mode it makes sure the mouse
//!   is still using its memory and our profile (in case G HUB or another program changed it).

use crate::config::{Config, Storage};
use crate::device::{self, feat, Battery, DevEvent, Device, Link, SW_AGENT};
use crate::hid::{self, Wake};
use crate::hidpp::{self, Error};
use crate::sys;
use std::cell::Cell;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_WARNING, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow, DispatchMessageW,
    GetCursorPos, GetMessageW, GetSystemMetrics, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SetForegroundWindow, SetMenuDefaultItem, TrackPopupMenu, TranslateMessage, HICON, MF_SEPARATOR,
    MF_STRING, MSG, SM_CXSMICON, TPM_BOTTOMALIGN, TPM_RIGHTBUTTON, WM_APP, WM_CLOSE, WM_COMMAND, WM_DESTROY,
    WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW, WS_OVERLAPPED,
};

const WM_TRAY: u32 = WM_APP + 1;
const WM_STATUS: u32 = WM_APP + 2;
const WM_NOTE: u32 = WM_APP + 3;
const MSG_POWERBROADCAST: u32 = 0x0218;
const MSG_DEVICECHANGE: u32 = 0x0219;
const PBT_SUSPEND: usize = 0x0004;
const PBT_RESUMESUSPEND: usize = 0x0007;
const PBT_RESUMEAUTOMATIC: usize = 0x0012;
const DBT_NODES_CHANGED: usize = 0x0007;
const ID_OPEN: usize = 1;
const ID_REAPPLY: usize = 2;
const ID_QUIT: usize = 3;

/// If the cursor was still for at least this long and then moves, assume the mouse may have woken up.
const IDLE_WAKE: Duration = Duration::from_secs(8);

enum Msg {
    Reapply,
    /// The window is about to restart the dongle.
    Hold,
    Suspend,
    Resume,
    Rescan,
    Quit,
}

static TX: OnceLock<(Mutex<Sender<Msg>>, Wake)> = OnceLock::new();
/// Text of the next notification.
static NOTE: Mutex<String> = Mutex::new(String::new());
static TIP: Mutex<String> = Mutex::new(String::new());
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
thread_local! {
    static ICON: Cell<HICON> = const { Cell::new(std::ptr::null_mut()) };
}

fn send(m: Msg) {
    if let Some(tx) = TX.get() {
        if let Ok(sender) = tx.0.lock() {
            let _ = sender.send(m);
        }
        tx.1.set();
    }
}

pub fn run() {
    if !sys::single_instance("Local\\PlumaAgent") {
        return;
    }
    sys::set_dpi_aware();
    let (tx, rx) = mpsc::channel();
    let wake = Wake::new();
    let _ = TX.set((Mutex::new(tx), wake));
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let class = sys::agent_class();
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.lpfnWndProc = Some(wndproc);
        wc.hInstance = hinst;
        wc.lpszClassName = class.as_ptr();
        RegisterClassW(&wc);
        let title = sys::wide("PlumaAgent");
        // Hidden window (not "message-only") so it receives power and device broadcasts.
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return;
        }
        TASKBAR_CREATED.store(RegisterWindowMessageW(sys::wide("TaskbarCreated").as_ptr()), Ordering::Relaxed);
        let size = GetSystemMetrics(SM_CXSMICON).max(16);
        let icon = sys::hicon_from_rgba(&sys::icon_rgba(size as u32), size);
        ICON.with(|i| i.set(icon));
        if let Ok(mut t) = TIP.lock() {
            *t = "Pluma · looking for the mouse…".into();
        }
        tray(hwnd, NIM_ADD);

        let hwnd_val = hwnd as usize;
        let worker = std::thread::spawn(move || hid_loop(rx, wake, hwnd_val));

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = worker.join();
    }
}

unsafe fn tray(hwnd: HWND, action: u32) {
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = ICON.with(|i| i.get());
    let tip = TIP.lock().map(|t| t.clone()).unwrap_or_default();
    let tip = if tip.is_empty() { "Pluma".to_string() } else { tip };
    for (i, c) in tip.encode_utf16().take(127).enumerate() {
        nid.szTip[i] = c;
    }
    Shell_NotifyIconW(action, &nid);
}

/// Shows the pending notification. Windows shows it as a regular toast.
unsafe fn show_note(hwnd: HWND) {
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NIF_INFO;
    nid.dwInfoFlags = NIIF_WARNING;
    let text = NOTE.lock().map(|t| t.clone()).unwrap_or_default();
    for (i, c) in "Pluma".encode_utf16().enumerate() {
        nid.szInfoTitle[i] = c;
    }
    for (i, c) in text.encode_utf16().take(255).enumerate() {
        nid.szInfo[i] = c;
    }
    Shell_NotifyIconW(NIM_MODIFY, &nid);
}

unsafe fn show_menu(hwnd: HWND) {
    let menu = CreatePopupMenu();
    let open = sys::wide("Open Pluma");
    let reapply = sys::wide("Reapply settings");
    let quit = sys::wide("Quit");
    AppendMenuW(menu, MF_STRING, ID_OPEN, open.as_ptr());
    AppendMenuW(menu, MF_STRING, ID_REAPPLY, reapply.as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    AppendMenuW(menu, MF_STRING, ID_QUIT, quit.as_ptr());
    SetMenuDefaultItem(menu, ID_OPEN as u32, 0);
    let mut pt = POINT { x: 0, y: 0 };
    GetCursorPos(&mut pt);
    SetForegroundWindow(hwnd);
    TrackPopupMenu(menu, TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, 0, hwnd, std::ptr::null());
    PostMessageW(hwnd, WM_NULL, 0, 0);
    DestroyMenu(menu);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            match (lp as u32) & 0xFFFF {
                WM_LBUTTONUP => {
                    let _ = sys::spawn_ui();
                }
                WM_RBUTTONUP => show_menu(hwnd),
                _ => {}
            }
            0
        }
        WM_STATUS => {
            tray(hwnd, NIM_MODIFY);
            0
        }
        sys::WM_AGENT_HOLD => {
            send(if wp == 1 { Msg::Hold } else { Msg::Rescan });
            0
        }
        WM_NOTE => {
            show_note(hwnd);
            0
        }
        WM_COMMAND => {
            match wp & 0xFFFF {
                ID_OPEN => {
                    let _ = sys::spawn_ui();
                }
                ID_REAPPLY => send(Msg::Reapply),
                ID_QUIT => {
                    DestroyWindow(hwnd);
                }
                _ => {}
            }
            0
        }
        MSG_POWERBROADCAST => {
            if wp == PBT_RESUMEAUTOMATIC || wp == PBT_RESUMESUSPEND {
                send(Msg::Resume);
            } else if wp == PBT_SUSPEND {
                send(Msg::Suspend);
            }
            1
        }
        MSG_DEVICECHANGE => {
            if wp == DBT_NODES_CHANGED {
                send(Msg::Rescan);
            }
            1
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            tray(hwnd, NIM_DELETE);
            send(Msg::Quit);
            PostQuitMessage(0);
            0
        }
        _ => {
            let tc = TASKBAR_CREATED.load(Ordering::Relaxed);
            if tc != 0 && msg == tc {
                // Explorer restarted: add the icon again.
                tray(hwnd, NIM_ADD);
                return 0;
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
    }
}

fn set_status(hwnd: usize, text: String) {
    if let Ok(mut t) = TIP.lock() {
        if *t == text {
            return;
        }
        *t = text;
    }
    unsafe {
        PostMessageW(hwnd as HWND, WM_STATUS, 0, 0);
    }
}

fn notify(hwnd: usize, text: String) {
    crate::log::write(&format!("notification: {text}"));
    if let Ok(mut n) = NOTE.lock() {
        *n = text;
    }
    unsafe {
        PostMessageW(hwnd as HWND, WM_NOTE, 0, 0);
    }
}

fn status_text(d: &Device, battery: Option<&Battery>) -> String {
    let name = if d.name.is_empty() { "Mouse" } else { d.name.as_str() };
    let mut s = format!("Pluma · {name}");
    if !d.online {
        s.push_str(" · asleep");
    } else if let Some(b) = battery {
        s.push_str(&format!(" · {}%", b.percent));
        if b.charging {
            s.push_str(" charging");
        }
    }
    s
}

/// Warns once when the battery gets low; warns again only after charging it.
#[derive(Default)]
struct LowBattery {
    warned: bool,
}

impl LowBattery {
    fn should_warn(&mut self, b: &Battery) -> bool {
        if b.charging || b.full || b.percent > 20 {
            self.warned = false;
        }
        let low = !b.charging && !b.full && b.percent <= 15;
        let warn = low && !self.warned;
        self.warned |= low;
        warn
    }
}

struct CursorWatch {
    last: Option<(i32, i32)>,
    moved_at: Instant,
    checked_at: Instant,
}

impl CursorWatch {
    fn new() -> Self {
        CursorWatch { last: sys::cursor_pos(), moved_at: Instant::now(), checked_at: Instant::now() }
    }

    /// true when the cursor moves after being still for ≥ IDLE_WAKE.
    fn woke(&mut self) -> bool {
        if self.checked_at.elapsed() < Duration::from_millis(500) {
            return false;
        }
        self.checked_at = Instant::now();
        let Some(p) = sys::cursor_pos() else { return false };
        if self.last == Some(p) {
            return false;
        }
        let was_idle = self.moved_at.elapsed() >= IDLE_WAKE;
        self.last = Some(p);
        self.moved_at = Instant::now();
        was_idle
    }
}

/// Checks that the mouse has what the user saved and fixes it if not.
fn reconcile(d: &mut Device) -> hidpp::Result<()> {
    let cfg = Config::load();
    let Some(owner) = &cfg.device else { return Ok(()) }; // nothing was ever saved
    d.check()?;
    if *owner != d.name {
        return Ok(());
    }
    let has_onboard = d.has(feat::ONBOARD_PROFILES);
    match cfg.storage {
        Storage::Onboard => {
            if has_onboard {
                match cfg.profile_sector {
                    // Some mice (PRO X 2) wake up on the factory profile: switch back to ours.
                    Some(sector) => {
                        let before = d.current_profile().unwrap_or(0);
                        if d.ensure_profile(sector)? {
                            crate::log::write(&format!("profile {before:#06X} → {sector:#06X} (fixed after wake-up)"));
                        }
                    }
                    None => {
                        if d.onboard_mode()? != 1 {
                            d.set_onboard_mode(1)?;
                            crate::log::write("onboard mode restored");
                        }
                    }
                }
            }
        }
        Storage::Software => {
            if has_onboard && d.onboard_mode()? != 2 {
                d.set_onboard_mode(2)?;
            }
            let want = cfg.active_dpi();
            let now = d.get_dpi()?;
            if now != want {
                d.set_dpi(want)?;
                crate::log::write(&format!("DPI {now} → {want} (reapplied after wake-up)"));
            }
            if let Some(hz) = cfg.report_rate_hz {
                if d.get_rate_hz().ok() != Some(hz) {
                    let _ = d.set_rate_hz(hz);
                }
            }
        }
    }
    Ok(())
}

/// After a device change, how long to wait for things to settle: the dongle shows up in several
/// pieces, one after another.
const SETTLE: Duration = Duration::from_millis(700);

fn hid_loop(rx: Receiver<Msg>, wake: Wake, hwnd: usize) {
    let mut dev: Option<Device> = None;
    // Interfaces present when `dev` was found, to know when to look again.
    let mut seen: Vec<String> = Vec::new();
    let mut battery: Option<Battery> = None;
    let mut low = LowBattery::default();
    let mut stuck = 0u32;
    let mut last_error = String::new();
    let mut verify_tries = 0u32;
    let mut cursor = CursorWatch::new();
    let start = Instant::now();
    let mut scan_at: Option<Instant> = Some(start);
    let mut verify_at: Option<Instant> = None;
    let mut battery_at: Option<Instant> = None;
    // After each burst of work, give back the memory that is no longer used.
    let mut trim_at: Option<Instant> = None;
    let due = |t: Option<Instant>| t.is_some_and(|t| Instant::now() >= t);
    let after = |ms: u64| Some(Instant::now() + Duration::from_millis(ms));

    loop {
        while let Ok(m) = rx.try_recv() {
            match m {
                Msg::Quit => return,
                Msg::Reapply => {
                    verify_at = after(0);
                    verify_tries = 0;
                }
                // Let go of the dongle while Windows sleeps: handles would be stale afterwards,
                // and could get in the way of restarting it.
                Msg::Suspend => {
                    dev = None;
                    scan_at = None;
                }
                Msg::Resume => {
                    dev = None;
                    scan_at = after(2000);
                }
                Msg::Hold => {
                    dev = None;
                    // In case the window never tells us to continue.
                    scan_at = after(60_000);
                }
                Msg::Rescan => scan_at = Some(Instant::now() + SETTLE),
            }
        }

        if due(scan_at) {
            scan_at = None;
            let paths = hid::interfaces();
            if dev.is_none() || paths != seen {
                // Close the old handles before opening anything.
                dev = None;
                match device::discover(&paths, SW_AGENT) {
                    Ok(mut d) => {
                        d.enable_receiver_notifications();
                        let how = if d.link == Link::Wired { "cable" } else { "dongle" };
                        let state = if d.online { "" } else { " (asleep)" };
                        crate::log::write(&format!("connected: {} through the {how}{state}", d.name));
                        stuck = 0;
                        last_error.clear();
                        verify_at = after(0);
                        verify_tries = 0;
                        battery_at = after(0);
                        dev = Some(d);
                    }
                    Err(e) => {
                        let text = e.to_string();
                        if text != last_error {
                            crate::log::write(&format!("no mouse: {text}"));
                            last_error = text;
                        }
                        battery = None;
                        stuck = if matches!(e, Error::DongleStuck(_)) { stuck + 1 } else { 0 };
                        // Once could be a dongle that is still starting.
                        if stuck == 3 {
                            notify(hwnd, "The dongle stopped responding. Open Pluma to restart it.".into());
                        }
                        let what = if stuck >= 3 { "the dongle isn't responding" } else { "mouse not found" };
                        set_status(hwnd, format!("Pluma · {what}"));
                        // With nothing plugged in there's nothing to retry: Windows will tell us.
                        if !paths.is_empty() {
                            scan_at = after(if stuck < 3 { 2000 } else { 15_000 });
                        }
                    }
                }
                seen = paths;
                trim_at = after(3000);
            }
        }

        if due(verify_at) {
            verify_at = None;
            trim_at = after(3000);
            match dev.as_mut().map(reconcile) {
                Some(Err(e)) if e.is_offline() && verify_tries < 10 => {
                    verify_tries += 1;
                    verify_at = after(1000);
                }
                // The connection itself is broken: open it again.
                Some(Err(Error::Hid(e))) => {
                    crate::log::write(&format!("connection lost: {e}"));
                    dev = None;
                    scan_at = Some(Instant::now() + SETTLE);
                }
                _ => {}
            }
        }

        if due(battery_at) {
            battery_at = after(600_000);
            trim_at = after(3000);
            if let Some(b) = dev.as_mut().filter(|d| d.online).and_then(|d| d.battery().ok()) {
                battery = Some(b);
            }
        }

        if let Some(b) = battery.as_ref().filter(|b| low.should_warn(b)) {
            notify(hwnd, format!("Mouse battery at {}%. Charge it soon: a low battery can cut the connection.", b.percent));
        }
        if let Some(d) = &dev {
            set_status(hwnd, status_text(d, battery.as_ref()));
        }
        if due(trim_at) && verify_at.is_none() {
            trim_at = None;
            sys::trim_memory();
        }

        // Sleep until something happens. The cursor is only watched as a backup for dongles that
        // don't report when the mouse wakes up.
        let watch_cursor = dev.as_ref().is_some_and(|d| d.link == Link::Receiver);
        let next = [scan_at, verify_at, battery_at, trim_at].into_iter().flatten().min();
        let mut timeout = next.map(|t| t.saturating_duration_since(Instant::now()));
        if watch_cursor {
            let second = Duration::from_secs(1);
            timeout = Some(timeout.map_or(second, |t| t.min(second)));
        }
        let Some(d) = dev.as_mut() else {
            wake.wait(timeout);
            continue;
        };
        match d.poll_event(timeout, Some(wake)) {
            Ok(Some(DevEvent::Link(true) | DevEvent::Reconfigure)) => {
                verify_at = after(300);
                verify_tries = 0;
                battery_at = after(2000);
            }
            Ok(Some(DevEvent::Battery(b))) => battery = Some(b),
            Ok(_) => {}
            Err(e) => {
                crate::log::write(&format!("disconnected: {e}"));
                dev = None;
                battery = None;
                scan_at = Some(Instant::now() + SETTLE);
                set_status(hwnd, "Pluma · mouse not found".into());
            }
        }
        if watch_cursor && cursor.woke() && verify_at.is_none() {
            verify_at = after(300);
            verify_tries = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn low_battery_warns_once_per_discharge() {
        let at = |percent, charging| Battery { percent, charging, full: false };
        let mut low = LowBattery::default();
        assert!(!low.should_warn(&at(40, false)));
        assert!(low.should_warn(&at(15, false)));
        assert!(!low.should_warn(&at(14, false)));
        assert!(!low.should_warn(&at(14, true)));
        assert!(low.should_warn(&at(13, false)));
    }
}
