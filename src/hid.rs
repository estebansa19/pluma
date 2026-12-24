//! Minimal Windows HID access: listing Logitech interfaces and overlapped reads/writes.
//!
//! Reads wait on kernel events, so an idle reader uses no CPU and learns about an unplugged
//! device immediately. Dropping a `Pipe` cancels its I/O and closes the handle at once: Windows
//! can't finish removing (or restarting) a USB device while a program still holds it open.

use std::time::{Duration, Instant};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_Device_IDW, CM_Get_Device_Interface_ListW, CM_Get_Device_Interface_List_SizeW, CM_Get_Parent,
    CM_Locate_DevNodeW, CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CM_LOCATE_DEVNODE_NORMAL, CR_SUCCESS,
};
use windows_sys::Win32::Devices::HumanInterfaceDevice::{
    HidD_FreePreparsedData, HidD_GetPreparsedData, HidD_SetNumInputBuffers, HidP_GetCaps, HIDP_CAPS,
    HIDP_STATUS_SUCCESS,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_FAILED, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForMultipleObjects, WaitForSingleObject, INFINITE};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

const GUID_HID: windows_sys::core::GUID = windows_sys::core::GUID::from_u128(0x4d1e55b2_f16f_11cf_88cb_001111000030);
const WRITE_TIMEOUT_MS: u32 = 500;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn last_error() -> String {
    std::io::Error::last_os_error().to_string()
}

/// Paths of the Logitech HID interfaces present right now, sorted. Doesn't open any device, so
/// it's cheap enough to use as a "did anything change?" check.
pub fn interfaces() -> Vec<String> {
    let mut buf: Vec<u16> = Vec::new();
    // The list can grow between both calls: retry a few times.
    for _ in 0..3 {
        let mut len = 0u32;
        unsafe {
            let flags = CM_GET_DEVICE_INTERFACE_LIST_PRESENT;
            if CM_Get_Device_Interface_List_SizeW(&mut len, &GUID_HID, std::ptr::null(), flags) != CR_SUCCESS {
                return Vec::new();
            }
            buf = vec![0; len as usize];
            if CM_Get_Device_Interface_ListW(&GUID_HID, std::ptr::null(), buf.as_mut_ptr(), len, flags) == CR_SUCCESS {
                break;
            }
        }
        buf.clear();
    }
    let mut out: Vec<String> = buf
        .split(|&c| c == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf16_lossy(s).to_ascii_lowercase())
        .filter(|p| p.contains("vid_046d"))
        .collect();
    out.sort_unstable();
    out
}

#[derive(Debug, Clone, Copy)]
pub struct Caps {
    pub usage_page: u16,
    pub usage: u16,
    input_len: u16,
    output_len: u16,
}

struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

fn open_handle(path: &str, access: u32) -> Result<Owned, String> {
    let h = unsafe {
        CreateFileW(
            wide(path).as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE { Err(last_error()) } else { Ok(Owned(h)) }
}

fn caps_of(h: &Owned) -> Option<Caps> {
    unsafe {
        let mut pre = 0;
        if HidD_GetPreparsedData(h.0, &mut pre) == 0 {
            return None;
        }
        let mut c: HIDP_CAPS = std::mem::zeroed();
        let ok = HidP_GetCaps(pre, &mut c) == HIDP_STATUS_SUCCESS;
        HidD_FreePreparsedData(pre);
        ok.then_some(Caps {
            usage_page: c.UsagePage,
            usage: c.Usage,
            input_len: c.InputReportByteLength,
            output_len: c.OutputReportByteLength,
        })
    }
}

/// Usage and report sizes of an interface (opened without read/write access).
pub fn caps(path: &str) -> Option<Caps> {
    caps_of(&open_handle(path, 0).ok()?)
}

/// One overlapped operation: the kernel writes to these addresses until it completes, so both
/// live on the heap and are only freed once the operation is over.
struct Op {
    ov: Box<OVERLAPPED>,
    buf: Vec<u8>,
    event: Owned,
}

impl Op {
    fn new(len: u16) -> Result<Op, String> {
        let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if event.is_null() {
            return Err(last_error());
        }
        let mut ov: Box<OVERLAPPED> = Box::new(unsafe { std::mem::zeroed() });
        ov.hEvent = event;
        Ok(Op { ov, buf: vec![0; len.max(1) as usize], event: Owned(event) })
    }
}

/// An open HID collection.
pub struct Pipe {
    file: Owned,
    read: Op,
    reading: bool,
    write: Op,
}

impl Pipe {
    pub fn open(path: &str) -> Result<Pipe, String> {
        let file = open_handle(path, GENERIC_READ | GENERIC_WRITE)?;
        let c = caps_of(&file).ok_or("couldn't read the device capabilities")?;
        unsafe {
            HidD_SetNumInputBuffers(file.0, 64);
        }
        let (read, write) = (Op::new(c.input_len)?, Op::new(c.output_len)?);
        Ok(Pipe { file, read, reading: false, write })
    }

    pub fn write(&mut self, data: &[u8]) -> Result<(), String> {
        let n = data.len().min(self.write.buf.len());
        self.write.buf.fill(0);
        self.write.buf[..n].copy_from_slice(&data[..n]);
        unsafe {
            let (buf, len) = (self.write.buf.as_ptr(), self.write.buf.len() as u32);
            let ok = WriteFile(self.file.0, buf, len, std::ptr::null_mut(), &mut *self.write.ov);
            if ok == 0 && GetLastError() != ERROR_IO_PENDING {
                return Err(last_error());
            }
            let timed_out = WaitForSingleObject(self.write.event.0, WRITE_TIMEOUT_MS) != WAIT_OBJECT_0;
            if timed_out {
                CancelIoEx(self.file.0, &*self.write.ov);
            }
            let mut done = 0u32;
            let ok = GetOverlappedResult(self.file.0, &*self.write.ov, &mut done, 1) != 0;
            match (ok, timed_out) {
                (true, _) => Ok(()),
                (false, true) => Err("the device stopped accepting data".into()),
                (false, false) => Err(last_error()),
            }
        }
    }

    /// Returns a report if one is ready, without waiting. Always leaves a read in flight.
    fn poll(&mut self) -> Result<Option<Vec<u8>>, String> {
        unsafe {
            if !self.reading {
                let (buf, len) = (self.read.buf.as_mut_ptr(), self.read.buf.len() as u32);
                let ok = ReadFile(self.file.0, buf, len, std::ptr::null_mut(), &mut *self.read.ov);
                if ok == 0 && GetLastError() != ERROR_IO_PENDING {
                    return Err(last_error());
                }
                self.reading = true;
            }
            let mut n = 0u32;
            if GetOverlappedResult(self.file.0, &*self.read.ov, &mut n, 0) != 0 {
                self.reading = false;
                return Ok(Some(self.read.buf[..n as usize].to_vec()));
            }
            if GetLastError() == ERROR_IO_INCOMPLETE {
                return Ok(None);
            }
            self.reading = false;
            Err(last_error())
        }
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        if self.reading {
            unsafe {
                CancelIoEx(self.file.0, &*self.read.ov);
                let mut n = 0u32;
                GetOverlappedResult(self.file.0, &*self.read.ov, &mut n, 1);
            }
        }
    }
}

/// Event that wakes up a thread blocked in `read_any` or `wait`. Copies share the same event.
#[derive(Clone, Copy)]
pub struct Wake(usize);

impl Wake {
    pub fn new() -> Wake {
        Wake(unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) } as usize)
    }

    pub fn set(self) {
        unsafe {
            windows_sys::Win32::System::Threading::SetEvent(self.0 as HANDLE);
        }
    }

    pub fn wait(self, timeout: Option<Duration>) {
        unsafe {
            WaitForSingleObject(self.0 as HANDLE, millis(timeout));
        }
    }
}

/// Rounded up, so a wait never returns just before its deadline and spins.
fn millis(d: Option<Duration>) -> u32 {
    d.map_or(INFINITE, |d| d.as_micros().div_ceil(1000).min(INFINITE as u128 - 1) as u32)
}

/// Waits for a report from any pipe. `None` = timed out or woken up through `wake`.
pub fn read_any(
    pipes: &mut [&mut Pipe],
    timeout: Option<Duration>,
    wake: Option<Wake>,
) -> Result<Option<Vec<u8>>, String> {
    let deadline = timeout.map(|t| Instant::now() + t);
    loop {
        for p in pipes.iter_mut() {
            if let Some(r) = p.poll()? {
                return Ok(Some(r));
            }
        }
        let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
        if left == Some(Duration::ZERO) {
            return Ok(None);
        }
        let mut events: Vec<HANDLE> = pipes.iter().map(|p| p.read.event.0).collect();
        events.extend(wake.map(|w| w.0 as HANDLE));
        let r = unsafe { WaitForMultipleObjects(events.len() as u32, events.as_ptr(), 0, millis(left)) };
        if r == WAIT_FAILED {
            return Err(last_error());
        }
        if wake.is_some() && r == WAIT_OBJECT_0 + pipes.len() as u32 {
            return Ok(None);
        }
    }
}

/// `\\?\hid#vid_046d&…#a&1eb22274&0&0001#{guid}` → `HID\VID_046D&…\A&1EB22274&0&0001`
fn instance_id(path: &str) -> Option<String> {
    let body = path.strip_prefix(r"\\?\")?;
    let end = body.rfind("#{")?;
    Some(body[..end].replace('#', r"\").to_ascii_uppercase())
}

/// Instance ID of the USB device (dongle or mouse) an interface belongs to.
pub fn usb_device_of(path: &str) -> Option<String> {
    let id = wide(&instance_id(path)?);
    unsafe {
        let mut node = 0u32;
        if CM_Locate_DevNodeW(&mut node, id.as_ptr(), CM_LOCATE_DEVNODE_NORMAL) != CR_SUCCESS {
            return None;
        }
        for _ in 0..4 {
            let mut parent = 0u32;
            if CM_Get_Parent(&mut parent, node, 0) != CR_SUCCESS {
                return None;
            }
            let mut buf = [0u16; 256];
            if CM_Get_Device_IDW(parent, buf.as_mut_ptr(), buf.len() as u32, 0) != CR_SUCCESS {
                return None;
            }
            let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            let id = String::from_utf16_lossy(&buf[..len]).to_ascii_uppercase();
            if id.starts_with(r"USB\VID_046D") && !id.contains("&MI_") {
                return Some(id);
            }
            node = parent;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_to_instance_id() {
        let p = r"\\?\hid#vid_046d&pid_c54d&mi_02&col02#a&1eb22274&0&0001#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        assert_eq!(instance_id(p).unwrap(), r"HID\VID_046D&PID_C54D&MI_02&COL02\A&1EB22274&0&0001");
    }

    #[test]
    fn waits_never_round_down() {
        assert_eq!(millis(None), INFINITE);
        assert_eq!(millis(Some(Duration::ZERO)), 0);
        assert_eq!(millis(Some(Duration::from_micros(300))), 1);
        assert_eq!(millis(Some(Duration::from_secs(1))), 1000);
    }

    #[test]
    fn wake_interrupts_a_wait() {
        let w = Wake::new();
        w.set();
        let t = Instant::now();
        w.wait(Some(Duration::from_secs(5)));
        assert!(t.elapsed() < Duration::from_secs(1));
    }
}
