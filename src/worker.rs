//! Thread that talks to the mouse on behalf of the window (the UI never blocks waiting on USB).

use crate::config::{Config, Storage};
use crate::device::{self, Battery, DevEvent, Device, DpiCaps, Link, OnboardSummary, SW_UI};
use crate::hid;
use crate::hidpp::Error;
use crate::onboard;
use crate::sys;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub name: String,
    pub link: Link,
    pub online: bool,
    pub battery: Option<Battery>,
    pub dpi_caps: Option<DpiCaps>,
    pub dpi: Option<u16>,
    pub rates: Vec<u32>,
    pub rate: Option<u32>,
    pub onboard: Option<OnboardSummary>,
}

pub enum Cmd {
    Refresh,
    Preview(u16),
    Save(Config),
    Battery,
    Restore,
    RestartDongle,
}

pub enum Evt {
    Snapshot(Box<Snapshot>),
    /// No usable mouse. `stuck` = the dongle is there but needs a restart.
    Missing { why: String, stuck: bool },
    Offline,
    Battery(Battery),
    Done { ok: bool, msg: String },
}

struct Worker {
    dev: Option<Device>,
    /// Interfaces present in the last search, to notice when something is plugged in or out.
    seen: Vec<String>,
    /// When to search again, once the devices settle.
    search_at: Option<Instant>,
}

/// How often to check on the connection while there's nothing else to do.
const CHECK_EVERY: Duration = Duration::from_millis(500);
/// The dongle shows up in several pieces: wait until they're all there.
const SETTLE: Duration = Duration::from_millis(700);

pub fn spawn(ctx: egui::Context) -> (Sender<Cmd>, Receiver<Evt>) {
    let (tx_cmd, rx_cmd) = mpsc::channel::<Cmd>();
    let (tx_evt, rx_evt) = mpsc::channel::<Evt>();
    std::thread::Builder::new()
        .name("pluma-hid".into())
        .spawn(move || {
            let mut w = Worker { dev: None, seen: Vec::new(), search_at: None };
            let emit = |e: Evt| {
                let _ = tx_evt.send(e);
                ctx.request_repaint();
            };
            loop {
                let mut cmd = match rx_cmd.recv_timeout(CHECK_EVERY) {
                    Ok(c) => c,
                    Err(RecvTimeoutError::Timeout) => {
                        w.watch(&emit);
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => return,
                };
                // If DPI previews piled up, only the last one matters.
                while let Cmd::Preview(_) = cmd {
                    match rx_cmd.try_recv() {
                        Ok(next) => cmd = next,
                        Err(_) => break,
                    }
                }
                match cmd {
                    Cmd::Refresh => w.refresh(&emit),
                    Cmd::Preview(dpi) => {
                        if let Some(d) = w.dev.as_mut().filter(|d| d.online) {
                            let _ = d.set_dpi(dpi);
                        }
                    }
                    Cmd::Battery => w.battery(&emit),
                    Cmd::Save(cfg) => {
                        crate::log::write(&format!(
                            "save: {:?} levels {:?} default {} rate {:?}",
                            cfg.storage, cfg.dpi_stages, cfg.default_stage, cfg.report_rate_hz
                        ));
                        let r = w.save(&cfg);
                        crate::log::write(&format!("save → {r:?}"));
                        let ok = r.is_ok();
                        emit(Evt::Done { ok, msg: r.unwrap_or_else(|e| e) });
                        w.refresh(&emit);
                    }
                    Cmd::RestartDongle => {
                        // Windows can't restart it while anyone has it open, the agent included.
                        w.dev = None;
                        sys::hold_agent(true);
                        std::thread::sleep(Duration::from_millis(300));
                        let r = device::restart_dongle();
                        sys::hold_agent(false);
                        crate::log::write(&format!("restart dongle → {r:?}"));
                        let (ok, msg) = match r {
                            Ok(()) => (true, "Dongle restarted.".to_string()),
                            Err(e) => (false, e),
                        };
                        emit(Evt::Done { ok, msg });
                        w.search_at = Some(Instant::now() + 2 * SETTLE);
                    }
                    Cmd::Restore => {
                        let r = w.restore();
                        crate::log::write(&format!("restore → {r:?}"));
                        let ok = r.is_ok();
                        emit(Evt::Done { ok, msg: r.unwrap_or_else(|e| e) });
                        w.refresh(&emit);
                    }
                }
            }
        })
        .expect("couldn't create the HID thread");
    (tx_cmd, rx_evt)
}

fn snapshot(d: &mut Device) -> Snapshot {
    Snapshot {
        battery: d.battery().ok(),
        dpi_caps: d.dpi_caps().ok(),
        dpi: d.get_dpi().ok(),
        rates: d.rate_options().unwrap_or_default(),
        rate: d.get_rate_hz().ok(),
        onboard: d.onboard_summary().ok(),
        name: d.name.clone(),
        link: d.link,
        online: d.online,
    }
}

fn offline_snapshot(d: &Device) -> Snapshot {
    Snapshot {
        name: if d.name.is_empty() { "Wireless mouse".into() } else { d.name.clone() },
        link: d.link,
        online: false,
        battery: None,
        dpi_caps: None,
        dpi: None,
        rates: Vec::new(),
        rate: None,
        onboard: None,
    }
}

impl Worker {
    /// Reads everything about the mouse again, looking for it if needed.
    fn refresh(&mut self, emit: &dyn Fn(Evt)) {
        if let Some(d) = &mut self.dev {
            match d.check() {
                Ok(()) => return emit(Evt::Snapshot(Box::new(snapshot(d)))),
                Err(e) if e.is_offline() => return emit(Evt::Snapshot(Box::new(offline_snapshot(d)))),
                Err(_) => self.dev = None, // unplugged: search again
            }
        }
        match self.find() {
            Ok(d) => {
                let s = if d.online { snapshot(d) } else { offline_snapshot(d) };
                emit(Evt::Snapshot(Box::new(s)));
            }
            Err(e) => emit(Evt::Missing { why: e.to_string(), stuck: matches!(e, Error::DongleStuck(_)) }),
        }
    }

    fn find(&mut self) -> Result<&mut Device, Error> {
        self.dev = None;
        self.search_at = None;
        self.seen = hid::interfaces();
        let mut d = device::discover(&self.seen, SW_UI)?;
        d.enable_receiver_notifications();
        Ok(self.dev.insert(d))
    }

    /// Runs while idle: notices right away when the mouse or the dongle come and go. Letting go
    /// of an unplugged dongle quickly matters, since Windows can't bring it back until we do.
    fn watch(&mut self, emit: &dyn Fn(Evt)) {
        let mut refresh = false;
        while let Some(d) = &mut self.dev {
            match d.poll_event(Some(Duration::ZERO), None) {
                Ok(Some(DevEvent::Battery(b))) => emit(Evt::Battery(b)),
                Ok(Some(DevEvent::Link(true) | DevEvent::Reconfigure)) => refresh = true,
                Ok(Some(DevEvent::Link(false))) => emit(Evt::Offline),
                Ok(Some(DevEvent::Other)) => {}
                Ok(None) => break,
                Err(_) => {
                    self.dev = None;
                    self.search_at = Some(Instant::now() + SETTLE);
                    emit(Evt::Offline);
                }
            }
        }
        if self.search_at.is_none() && hid::interfaces() != self.seen {
            self.search_at = Some(Instant::now() + SETTLE);
        }
        if self.search_at.is_some_and(|t| Instant::now() >= t) {
            self.dev = None;
            refresh = true;
        }
        if refresh {
            self.refresh(emit);
        }
    }

    /// The mouse, ready to talk to. If the connection broke, opens it again once.
    fn ready(&mut self) -> Result<&mut Device, String> {
        let alive = match &mut self.dev {
            Some(d) => match d.check() {
                Err(e) if e.is_offline() => return Err(format!("Couldn't talk to the mouse: {e}")),
                r => r.is_ok(),
            },
            None => false,
        };
        if !alive {
            self.find().map_err(|e| e.to_string())?;
        }
        let d = self.dev.as_mut().ok_or("No mouse is connected.")?;
        d.check().map_err(|e| format!("Couldn't talk to the mouse: {e}"))?;
        Ok(d)
    }

    fn battery(&mut self, emit: &dyn Fn(Evt)) {
        let Some(d) = &mut self.dev else { return };
        match d.ping() {
            Ok(_) => {
                if let Ok(b) = d.battery() {
                    emit(Evt::Battery(b));
                }
            }
            Err(e) if e.is_offline() => emit(Evt::Offline),
            Err(_) => {
                self.dev = None;
                self.search_at = Some(Instant::now() + SETTLE);
                emit(Evt::Offline);
            }
        }
    }

    fn save(&mut self, cfg: &Config) -> Result<String, String> {
        let d = self.ready()?;
        let mut c = cfg.clone();
        let msg = match cfg.storage {
            Storage::Onboard => {
                let code = cfg.report_rate_hz.and_then(|hz| d.profile_rate_code(hz));
                let (msg, sector) = d
                    .save_onboard(&cfg.dpi_stages, cfg.default_stage, code, &Config::backup_dir())
                    .map_err(|e| e.to_string())?;
                c.profile_sector = Some(sector);
                msg
            }
            Storage::Software => {
                d.apply_software(cfg.active_dpi(), cfg.report_rate_hz).map_err(|e| e.to_string())?;
                c.profile_sector = None;
                "Settings applied.".to_string()
            }
        };
        c.device = Some(d.name.clone());
        c.save().map_err(|e| format!("Applied to the mouse, but the configuration couldn't be saved: {e}"))?;
        Ok(msg)
    }

    fn restore(&mut self) -> Result<String, String> {
        let d = self.ready()?;
        let path = onboard::list_backups(&Config::backup_dir())
            .into_iter()
            .next()
            .ok_or("There are no backups.")?;
        let b = onboard::read_backup(&path).map_err(|e| format!("Couldn't read the backup: {e}"))?;
        d.restore_backup(&b).map_err(|e| e.to_string())?;
        Ok("Mouse memory restored to how it was before Pluma.".into())
    }
}
