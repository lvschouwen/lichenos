//! The SDIO path's counters (directive §7: throughput and errors, buffer-pool use, queue saturation and drops). Plain
//! saturating counters; the kernel prints them on the diag line and nothing here resets them.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub rx_frames: u32,
    pub rx_bytes: u32,
    pub tx_frames: u32,
    pub tx_bytes: u32,
    /// Received packets shorter than their own header says, or with an unusable header.
    pub rx_short: u32,
    pub rx_bad: u32,
    /// Completions the books could not place (hardware and software disagree).
    pub rx_spurious: u32,
    /// A transmit completion with no frame in flight.
    pub tx_spurious: u32,
    /// Times a received frame waited for want of a free transmit buffer.
    pub tx_stall: u32,
    /// Control messages the peer's minor could not take, and heartbeats that found no buffer.
    pub ctl_dropped: u32,
    pub hb_dropped: u32,
    /// A diag line replaced by a newer one before it was sent, and lines cut to fit.
    pub line_overwritten: u32,
    pub line_truncated: u32,
    pub echo: u32,
    /// Diag bodies refused for an unknown or misdirected kind byte.
    pub diag_bad_kind: u32,
    pub backlight_reqs: u32,
    pub backlight_bad: u32,
    pub backlight_unapplied: u32,
    pub quiesce: u32,
    /// Wi-Fi channel bodies taken (#770), and the ones refused (unknown kind, bad length, invalid credentials).
    pub wifi_reqs: u32,
    pub wifi_bad: u32,
    /// The Ethernet channel (#870), not in the diag line (its field set is pinned; `NetLog` prints them): frames accepted from
    /// the host for the radio, bodies refused, frames sent to the host, NOT_UP signals sent, and frames dropped because the
    /// station was down (either direction), no session was up, or a queue was full (either direction, tail drop). From the air the
    /// queue is full only for a host that has read nothing for `NET_STALL_MS`: a unicast frame in `net_drop_full` means that the
    /// host stood still that long, not that the air was faster than the link (those frames wait in the driver).
    pub net_rx: u32,
    pub net_bad: u32,
    pub net_tx: u32,
    pub net_notup: u32,
    pub net_drop_down: u32,
    pub net_drop_full: u32,
    /// Tail drops of group-addressed frames (broadcast, multicast) from the air: LAN chatter nobody asked for, not a loss.
    pub net_drop_grp: u32,
    pub peer_lost: u32,
    pub up: u32,
    pub resyncs: u32,
    /// Hardware error interrupts: descriptor errors, receive overflow, transmit underflow.
    pub hw_desc: u32,
    pub hw_ovf: u32,
    pub hw_udf: u32,
}

impl Stats {
    pub fn bump(c: &mut u32) {
        *c = c.saturating_add(1);
    }
    pub fn add(c: &mut u32, n: usize) {
        *c = c.saturating_add(u32::try_from(n).unwrap_or(u32::MAX));
    }

    /// Every counter as `(key, value)`, in the order of the diag line.
    pub fn fields(&self, mut put: impl FnMut(&'static str, u32)) {
        put("sd_rx", self.rx_frames);
        put("sd_rxb", self.rx_bytes);
        put("sd_tx", self.tx_frames);
        put("sd_txb", self.tx_bytes);
        put("sd_short", self.rx_short);
        put("sd_bad", self.rx_bad);
        put("sd_spur", self.rx_spurious);
        put("sd_txspur", self.tx_spurious);
        put("sd_stall", self.tx_stall);
        put("sd_drop", self.ctl_dropped.saturating_add(self.hb_dropped).saturating_add(self.line_overwritten));
        put("sd_badkind", self.diag_bad_kind);
        put("sd_lost", self.peer_lost);
        put("sd_up", self.up);
        put("sd_resync", self.resyncs);
        put("sd_hwerr", self.hw_desc.saturating_add(self.hw_ovf).saturating_add(self.hw_udf));
    }
}

/// The Ethernet channel's counters as the C6 log line says them, from the air's side: `tx` frames the radio was given to send,
/// `rx` frames it received and passed to the host, `lost` those of `tx` that the access point never acknowledged (the radio
/// thread knows them, [`NetCounters::with_lost`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetCounters {
    pub tx: u32,
    pub rx: u32,
    pub drop_down: u32,
    pub drop_full: u32,
    pub drop_grp: u32,
    pub notup: u32,
    pub lost: u32,
}

impl NetCounters {
    pub const fn with_lost(self, lost: u32) -> Self {
        NetCounters { lost, ..self }
    }
}

impl Stats {
    pub fn net(&self) -> NetCounters {
        NetCounters {
            tx: self.net_rx,
            rx: self.net_tx,
            drop_down: self.net_drop_down,
            drop_full: self.net_drop_full,
            drop_grp: self.net_drop_grp,
            notup: self.net_notup,
            lost: 0,
        }
    }
}

/// How often the Ethernet counters may be logged and when: at most once per `PERIOD_MS`, and only when something changed since
/// the last line, so an idle badge prints nothing. The line carries counts only (no payload, no address).
#[derive(Clone, Copy, Debug, Default)]
pub struct NetLog {
    last: NetCounters,
    next_ms: u32,
    started: bool,
}

impl NetLog {
    pub const PERIOD_MS: u32 = 10_000;

    pub const fn new() -> Self {
        NetLog {
            last: NetCounters { tx: 0, rx: 0, drop_down: 0, drop_full: 0, drop_grp: 0, notup: 0, lost: 0 },
            next_ms: 0,
            started: false,
        }
    }

    /// The counters to print now, or `None`. `now_ms` wraps.
    pub fn due(&mut self, now_ms: u32, c: NetCounters) -> Option<NetCounters> {
        if c == self.last || (self.started && now_ms.wrapping_sub(self.next_ms) >= 1 << 31) {
            return None;
        }
        self.started = true;
        self.last = c;
        self.next_ms = now_ms.wrapping_add(Self::PERIOD_MS);
        Some(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_only_when_something_changed_and_at_most_every_ten_seconds() {
        let mut l = NetLog::new();
        let idle = NetCounters::default();
        assert_eq!(l.due(0, idle), None, "nothing happened: nothing printed");
        let a = NetCounters { tx: 3, rx: 5, ..idle };
        assert_eq!(l.due(1_000, a), Some(a));
        let b = NetCounters { rx: 6, ..a };
        assert_eq!(l.due(5_000, b), None, "inside the period");
        assert_eq!(l.due(11_000, b), Some(b));
        assert_eq!(l.due(30_000, b), None, "unchanged");
        // the 32-bit clock wraps
        let mut w = NetLog::new();
        assert!(w.due(u32::MAX - 100, a).is_some());
        assert_eq!(w.due(u32::MAX - 50, b), None);
        assert!(w.due(10_000, b).is_some());
    }

    #[test]
    fn the_counters_are_the_airs_view_of_the_links() {
        let s = Stats { net_rx: 7, net_tx: 9, net_notup: 2, net_drop_down: 3, net_drop_full: 4, ..Stats::default() };
        let want = NetCounters { tx: 7, rx: 9, drop_down: 3, drop_full: 4, drop_grp: 0, notup: 2, lost: 0 };
        assert_eq!(s.net(), want);
        // a frame that nobody acknowledged is news of its own
        let mut l = NetLog::new();
        assert!(l.due(0, want).is_some());
        assert_eq!(l.due(NetLog::PERIOD_MS, want.with_lost(1)), Some(NetCounters { lost: 1, ..want }));
    }
}
