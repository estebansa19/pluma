//! HID++ (1.0 and 2.0) transport and messaging.
//!
//! On Windows every HID top-level collection shows up as a separate device: short reports
//! (0x10, 7 bytes) travel over the FF00:0001 collection and long reports (0x11, 20 bytes)
//! over FF00:0002. Every HID++ 2.0 request is sent as a long report; the short collection is
//! used for receiver registers (HID++ 1.0), their errors and notifications.

use crate::hid::{self, Pipe, Wake};
use std::collections::VecDeque;
use std::fmt;
use std::time::{Duration, Instant};

const USAGE_PAGE_HIDPP: u16 = 0xFF00;
const USAGE_SHORT: u16 = 0x0001;
const USAGE_LONG: u16 = 0x0002;

pub const REPORT_SHORT: u8 = 0x10;
pub const REPORT_LONG: u8 = 0x11;
pub const REPORT_VERY_LONG: u8 = 0x12;
const LONG_LEN: usize = 20;

/// Device index used to talk to a wired mouse (or to the receiver itself).
pub const INDEX_DIRECT: u8 = 0xFF;
const SUB_ERROR_10: u8 = 0x8F;
const SUB_ERROR_20: u8 = 0xFF;
const MAX_PENDING: usize = 64;

#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    Hid(String),
    Timeout,
    Hidpp10(u8),
    Hidpp20(u8),
    Unsupported(&'static str),
    Invalid(String),
    /// The dongle is plugged in but can't be used until it's restarted.
    DongleStuck(&'static str),
}

impl Error {
    /// The mouse exists but can't be reached right now (asleep, off or out of range).
    pub fn is_offline(&self) -> bool {
        matches!(self, Error::Timeout | Error::Hidpp10(0x04) | Error::Hidpp10(0x09))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Hid(e) => write!(f, "USB/HID error: {e}"),
            Error::Timeout => write!(f, "the mouse did not respond in time"),
            Error::Hidpp10(c) => write!(f, "{} (HID++ 1.0, code 0x{c:02X})", hidpp10_msg(*c)),
            Error::Hidpp20(c) => write!(f, "{} (HID++ 2.0, code 0x{c:02X})", hidpp20_msg(*c)),
            Error::Unsupported(what) => write!(f, "this mouse does not support: {what}"),
            Error::Invalid(m) => write!(f, "{m}"),
            Error::DongleStuck(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for Error {}

fn hidpp10_msg(c: u8) -> &'static str {
    match c {
        0x01 => "invalid sub-command",
        0x02 => "invalid address",
        0x03 => "invalid value",
        0x04 => "could not connect to the mouse",
        0x05 => "too many devices",
        0x06 => "already exists",
        0x07 => "receiver busy",
        0x08 => "no device paired in that slot",
        0x09 => "the mouse is asleep or turned off",
        0x0A => "request unavailable",
        0x0B => "invalid parameter",
        _ => "receiver error",
    }
}

fn hidpp20_msg(c: u8) -> &'static str {
    match c {
        0x01 => "unknown error",
        0x02 => "invalid argument",
        0x03 => "value out of range",
        0x04 => "hardware error",
        0x05 => "internal error",
        0x06 => "invalid feature index",
        0x07 => "invalid function",
        0x08 => "the mouse is busy",
        0x09 => "unsupported",
        _ => "mouse error",
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// A pair of HID++ collections (long + optional short) belonging to the same receiver or mouse.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub long_path: String,
    pub short_path: Option<String>,
}

/// Key used to pair the COL01/COL02 collections of the same interface:
/// `\\?\hid#vid_046d&pid_c54d&mi_02&col02#a&1eb22274&0&0001#{guid}` → `vid_046d&pid_c54d&mi_02#a&1eb22274&0`
fn collection_key(path: &str) -> String {
    let parts: Vec<&str> = path.split('#').collect();
    if parts.len() < 3 {
        return path.to_string();
    }
    let ids: Vec<&str> = parts[1].split('&').filter(|p| !p.starts_with("col")).collect();
    let inst = parts[2].rfind('&').map_or(parts[2], |i| &parts[2][..i]);
    format!("{}#{}", ids.join("&"), inst)
}

/// HID++ collections among the given interface paths.
pub fn candidates(paths: &[String]) -> Vec<Candidate> {
    let mut longs = Vec::new();
    let mut shorts = Vec::new();
    for p in paths {
        match hid::caps(p) {
            Some(c) if c.usage_page == USAGE_PAGE_HIDPP && c.usage == USAGE_LONG => longs.push(p),
            Some(c) if c.usage_page == USAGE_PAGE_HIDPP && c.usage == USAGE_SHORT => shorts.push(p),
            _ => {}
        }
    }
    longs
        .into_iter()
        .map(|l| {
            let key = collection_key(l);
            let short = shorts.iter().find(|s| collection_key(s) == key);
            Candidate { long_path: l.clone(), short_path: short.map(|s| s.to_string()) }
        })
        .collect()
}

fn is_notification(r: &[u8]) -> bool {
    match r.first() {
        Some(&REPORT_SHORT) => r.len() >= 3 && r[2] < 0x80,
        Some(&REPORT_LONG) | Some(&REPORT_VERY_LONG) => {
            r.len() >= 4 && r[2] != SUB_ERROR_20 && (r[3] & 0x0F) == 0
        }
        _ => false,
    }
}

/// Raw report I/O. A trait so tests can simulate a dongle.
pub trait Io {
    fn write(&mut self, report: &[u8]) -> std::result::Result<(), String>;
    /// `None` = nothing arrived before the timeout, or `wake` was signaled.
    fn read(&mut self, timeout: Option<Duration>, wake: Option<Wake>) -> std::result::Result<Option<Vec<u8>>, String>;
    fn has_short(&self) -> bool;
}

struct Pipes {
    long: Pipe,
    short: Option<Pipe>,
}

impl Io for Pipes {
    fn write(&mut self, report: &[u8]) -> std::result::Result<(), String> {
        match (report[0], &mut self.short) {
            (REPORT_SHORT, Some(s)) => s.write(report),
            _ => self.long.write(report),
        }
    }

    fn read(&mut self, timeout: Option<Duration>, wake: Option<Wake>) -> std::result::Result<Option<Vec<u8>>, String> {
        match &mut self.short {
            Some(s) => hid::read_any(&mut [s, &mut self.long], timeout, wake),
            None => hid::read_any(&mut [&mut self.long], timeout, wake),
        }
    }

    fn has_short(&self) -> bool {
        self.short.is_some()
    }
}

pub struct Transport {
    io: Box<dyn Io>,
    pending: VecDeque<Vec<u8>>,
}

impl Transport {
    pub fn open(c: &Candidate) -> Result<Transport> {
        let long = Pipe::open(&c.long_path).map_err(Error::Hid)?;
        // If the short collection exists it's required: receiver errors and "the mouse woke up"
        // notifications arrive there. Right after plugging in, it may not be ready yet.
        let short = c.short_path.as_ref().map(|p| Pipe::open(p)).transpose().map_err(Error::Hid)?;
        Ok(Transport::new(Box::new(Pipes { long, short })))
    }

    pub fn new(io: Box<dyn Io>) -> Transport {
        Transport { io, pending: VecDeque::new() }
    }

    pub fn has_short(&self) -> bool {
        self.io.has_short()
    }

    fn stash(&mut self, r: Vec<u8>) {
        if is_notification(&r) {
            if self.pending.len() >= MAX_PENDING {
                self.pending.pop_front();
            }
            self.pending.push_back(r);
        }
    }

    /// Next notification/event (the ones that arrived while waiting for responses come first).
    pub fn next_report(&mut self, timeout: Option<Duration>, wake: Option<Wake>) -> Result<Option<Vec<u8>>> {
        if let Some(r) = self.pending.pop_front() {
            return Ok(Some(r));
        }
        self.io.read(timeout, wake).map_err(Error::Hid)
    }

    /// HID++ 2.0 request: function `func` of the feature at index `feature`; 16-byte response.
    pub fn request(
        &mut self,
        dev: u8,
        feature: u8,
        func: u8,
        sw: u8,
        params: &[u8],
        timeout: Duration,
    ) -> Result<[u8; 16]> {
        let mut out = [0u8; LONG_LEN];
        out[0] = REPORT_LONG;
        out[1] = dev;
        out[2] = feature;
        out[3] = (func << 4) | (sw & 0x0F);
        let n = params.len().min(16);
        out[4..4 + n].copy_from_slice(&params[..n]);
        self.io.write(&out).map_err(Error::Hid)?;

        let deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(Error::Timeout);
            }
            let Some(r) = self.io.read(Some(deadline - now), None).map_err(Error::Hid)? else { continue };
            if r.len() >= 7 && r[1] == dev {
                match r[0] {
                    REPORT_LONG | REPORT_VERY_LONG if r.len() >= LONG_LEN => {
                        if r[2] == SUB_ERROR_20 && r[3] == feature && r[4] == out[3] {
                            return Err(Error::Hidpp20(r[5]));
                        }
                        if r[2] == feature && r[3] == out[3] {
                            let mut p = [0u8; 16];
                            p.copy_from_slice(&r[4..20]);
                            return Ok(p);
                        }
                    }
                    REPORT_SHORT => {
                        if r[2] == SUB_ERROR_10 && r[3] == feature && r[4] == out[3] {
                            return Err(Error::Hidpp10(r[5]));
                        }
                    }
                    _ => {}
                }
            }
            self.stash(r);
        }
    }

    /// HID++ 1.0 register access (receiver). `sub_id` 0x80 = write, 0x81 = read.
    pub fn register(
        &mut self,
        dev: u8,
        sub_id: u8,
        address: u8,
        params: [u8; 3],
        timeout: Duration,
    ) -> Result<[u8; 3]> {
        if !self.has_short() {
            return Err(Error::Unsupported("short HID++ messages"));
        }
        let out = [REPORT_SHORT, dev, sub_id, address, params[0], params[1], params[2]];
        self.io.write(&out).map_err(Error::Hid)?;

        let deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(Error::Timeout);
            }
            let Some(r) = self.io.read(Some(deadline - now), None).map_err(Error::Hid)? else { continue };
            if r[0] == REPORT_SHORT && r.len() >= 7 && r[1] == dev {
                if r[2] == SUB_ERROR_10 && r[3] == sub_id && r[4] == address {
                    return Err(Error::Hidpp10(r[5]));
                }
                if r[2] == sub_id && r[3] == address {
                    return Ok([r[4], r[5], r[6]]);
                }
            }
            self.stash(r);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairs_collections() {
        let a = collection_key(r"\\?\hid#vid_046d&pid_c54d&mi_02&col01#a&1eb22274&0&0000#{4d1e55b4-f16f-11cf-88cb-001111000030}");
        let b = collection_key(r"\\?\hid#vid_046d&pid_c54d&mi_02&col02#a&1eb22274&0&0001#{4d1e55b4-f16f-11cf-88cb-001111000030}");
        assert_eq!(a, b);
    }
}
