//! The Wi-Fi analyser page's model (#705): what the radio's last scan says about each 2.4 GHz channel. For every channel,
//! how many access points use it, the strongest of them and how many are near enough to share its air (centres closer
//! than 22 MHz, so four channels either side), plus the quietest of the three channels that do not overlap (1, 6, 11).
//!
//! Unlike the network list it counts every access point the radio heard: a hidden one, a saved one and the same name
//! from several access points all take air. It reads the scan through the same `WifiPort` as the list (no new op) and asks
//! for a scan at most once per `SCAN_GAP_MS` (the radio is shared with the station). Nothing here prints or logs an SSID:
//! only channels, counts and signal levels leave the model.
use crate::wifi::{PortError, WifiPort, NOT_READY};
use lichen_sdk::system::{ScanState, WifiNetwork, WifiStatus};

/// The 2.4 GHz channels (14 is Japan's, shown only when something uses it).
pub const CHANNELS: usize = 14;
/// The access points the radio keeps from a scan (the C6 keeps the strongest 36).
pub const APS_MAX: u8 = 36;
/// The shortest time between two scans this page asks for.
pub const SCAN_GAP_MS: u32 = 10_000;
/// A scan that has not finished after this long is reported, not waited for (ui-standard 5).
pub const SCAN_TIMEOUT_MS: u32 = 20_000;
/// The radio's state is read this often while a scan runs.
pub const POLL_MS: u32 = 500;
/// The signal a bar spans: -100 dBm is empty, -30 dBm full.
const BAR_FLOOR_DBM: i32 = -100;
const BAR_CEIL_DBM: i32 = -30;

/// One channel of a scan.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Channel {
    /// Access points whose primary channel this is.
    pub aps: u8,
    /// The strongest of them, in dBm.
    pub strongest: Option<i8>,
    /// Access points on this channel or one whose 22 MHz overlaps it.
    pub near: u8,
}

/// A scan, channel by channel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Analysis {
    /// Channels 1 to 14, index 0 for channel 1.
    pub channels: [Channel; CHANNELS],
    /// Every access point counted (those on a channel outside 1..14 too).
    pub total: u8,
    /// Access points reported on a channel outside 1..14 (another band): counted in `total`, shown nowhere else.
    pub elsewhere: u8,
}

/// The centre of 2.4 GHz channel `c` in MHz (1..=13 every 5 MHz from 2412, 14 at 2484); None outside the band.
pub const fn centre_mhz(c: u8) -> Option<u32> {
    match c {
        1..=13 => Some(2407 + 5 * c as u32),
        14 => Some(2484),
        _ => None,
    }
}

/// Whether access points on channels `a` and `b` share air: their 22 MHz wide signals overlap.
pub const fn overlaps(a: u8, b: u8) -> bool {
    match (centre_mhz(a), centre_mhz(b)) {
        (Some(x), Some(y)) => x.abs_diff(y) < 22,
        _ => false,
    }
}

impl Analysis {
    /// The analysis of the access points `aps` (a scan's list, in any order).
    pub fn of<'a>(aps: impl IntoIterator<Item = &'a WifiNetwork>) -> Analysis {
        let mut a = Analysis::default();
        for n in aps {
            a.total = a.total.saturating_add(1);
            let Some(ch) = a.channel_mut(n.channel) else {
                a.elsewhere = a.elsewhere.saturating_add(1);
                continue;
            };
            ch.aps = ch.aps.saturating_add(1);
            ch.strongest = Some(ch.strongest.map_or(n.rssi, |s| s.max(n.rssi)));
            for (i, c) in a.channels.iter_mut().enumerate() {
                if overlaps(n.channel, i as u8 + 1) {
                    c.near = c.near.saturating_add(1);
                }
            }
        }
        a
    }

    /// Channel `c` (1..=14).
    pub fn channel(&self, c: u8) -> Option<&Channel> {
        self.channels.get(usize::from(c).checked_sub(1)?)
    }

    fn channel_mut(&mut self, c: u8) -> Option<&mut Channel> {
        self.channels.get_mut(usize::from(c).checked_sub(1)?)
    }

    /// The channels the page shows: 1 to 13, and 14 when an access point uses it.
    pub fn shown(&self) -> u8 {
        if self.channels[13].aps > 0 {
            14
        } else {
            13
        }
    }

    /// The quietest of channels 1, 6 and 11 (they do not overlap one another): fewest access points sharing its air, then
    /// the weakest strongest one, then the lowest channel. None before any scan found anything.
    pub fn quietest(&self) -> Option<u8> {
        if self.total == 0 {
            return None;
        }
        [1u8, 6, 11].into_iter().min_by_key(|&c| {
            let ch = self.channel(c).copied().unwrap_or_default();
            (ch.near, ch.strongest.unwrap_or(i8::MIN), c)
        })
    }
}

/// How full a channel's bar is, in thousandths, for its strongest signal (`BAR_FLOOR_DBM` empty, `BAR_CEIL_DBM` full).
pub fn bar_permille(rssi: Option<i8>) -> u16 {
    let Some(r) = rssi else { return 0 };
    let r = i32::from(r).clamp(BAR_FLOOR_DBM, BAR_CEIL_DBM);
    ((r - BAR_FLOOR_DBM) * 1000 / (BAR_CEIL_DBM - BAR_FLOOR_DBM)) as u16
}

/// Where a scan of this page stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scan {
    /// No scan was read yet.
    None,
    /// Asked at this time (ms), waiting for the radio.
    Asked(u32),
    /// Read: the analysis is of the scan that ended at this time (ms).
    Read(u32),
}

/// The analyser page: the last scan's analysis and the scan this page asked for.
pub struct Analyser {
    analysis: Analysis,
    scan: Scan,
    last_ask: Option<u32>,
    last_poll: u32,
    notice: &'static str,
}

impl Default for Analyser {
    fn default() -> Self {
        Analyser::new()
    }
}

impl Analyser {
    pub const fn new() -> Self {
        Analyser {
            analysis: Analysis {
                channels: [Channel { aps: 0, strongest: None, near: 0 }; CHANNELS],
                total: 0,
                elsewhere: 0,
            },
            scan: Scan::None,
            last_ask: None,
            last_poll: 0,
            notice: "",
        }
    }

    pub fn analysis(&self) -> &Analysis {
        &self.analysis
    }
    pub fn scan(&self) -> Scan {
        self.scan
    }
    pub fn scanning(&self) -> bool {
        matches!(self.scan, Scan::Asked(_))
    }
    /// Why the last scan did not give a list, or "" (ui-standard 5: a wait ends in a notice).
    pub fn notice(&self) -> &'static str {
        self.notice
    }

    /// The page opens: take the scan the radio already holds (the list page's), so the bars show at once.
    pub fn open<P: WifiPort>(&mut self, port: &mut P, now: u32) {
        self.notice = "";
        match port.status() {
            Ok(st) if st.scan == ScanState::Done => self.read(port, &st, now),
            Ok(_) | Err(_) if self.scan == Scan::None => self.ask(port, now),
            _ => {}
        }
    }

    /// Enter: scan again, unless the last ask was less than `SCAN_GAP_MS` ago.
    pub fn rescan<P: WifiPort>(&mut self, port: &mut P, now: u32) {
        if self.scanning() {
            return;
        }
        if let Some(at) = self.last_ask
            && now.wrapping_sub(at) < SCAN_GAP_MS
        {
            self.notice = "Scanned a moment ago. Try again in a few seconds.";
            return;
        }
        self.ask(port, now);
    }

    fn ask<P: WifiPort>(&mut self, port: &mut P, now: u32) {
        self.notice = match port.scan() {
            Ok(()) => {
                self.scan = Scan::Asked(now);
                self.last_ask = Some(now);
                ""
            }
            Err(PortError::Busy) => "A scan is still being asked. Try again in a moment.",
            Err(PortError::Unavailable) => NOT_READY,
            Err(_) => "Could not start a scan.",
        };
    }

    /// Time passes: while a scan runs, read the radio's state and take the list when it is done.
    pub fn poll<P: WifiPort>(&mut self, port: &mut P, now: u32) {
        let Scan::Asked(at) = self.scan else { return };
        if now.wrapping_sub(self.last_poll) < POLL_MS {
            return;
        }
        self.last_poll = now;
        let st = port.status().ok();
        match st.map(|s| s.scan) {
            Some(ScanState::Done) => {
                if let Some(st) = st {
                    self.read(port, &st, now);
                }
            }
            Some(ScanState::Busy) => self.end("Cannot scan while joining. Try again in a moment."),
            Some(ScanState::Fault) => self.end("The radio could not scan. Try again."),
            // the kernel dropped the scan: the radio was switched off, or the link to it was lost
            Some(ScanState::Idle) => self.end(NOT_READY),
            _ if now.wrapping_sub(at) > SCAN_TIMEOUT_MS => {
                self.end("The scan did not finish. Press Enter to try again.")
            }
            _ => {}
        }
    }

    fn end(&mut self, why: &'static str) {
        self.scan = if self.analysis.total > 0 { Scan::Read(self.read_at()) } else { Scan::None };
        self.notice = why;
    }

    fn read_at(&self) -> u32 {
        match self.scan {
            Scan::Read(t) | Scan::Asked(t) => t,
            Scan::None => 0,
        }
    }

    /// Reads every access point of the finished scan `st` (at most `APS_MAX`, the radio's own bound).
    fn read<P: WifiPort>(&mut self, port: &mut P, st: &WifiStatus, now: u32) {
        let mut aps = [None; APS_MAX as usize];
        for (i, slot) in (0..st.scan_count.min(APS_MAX)).zip(aps.iter_mut()) {
            match port.network(i) {
                Ok(Some(n)) => *slot = Some(n),
                _ => break,
            }
        }
        self.analysis = Analysis::of(aps.iter().flatten());
        self.scan = Scan::Read(now);
        self.notice = if self.analysis.total == 0 { "No networks heard. Move closer and press Enter." } else { "" };
    }
}

#[cfg(test)]
mod tests;
