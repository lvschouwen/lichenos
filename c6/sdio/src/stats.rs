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
    /// The Ethernet channel (#870): frames to the radio, frames dropped (no station or no room), bodies refused, frames and NOT_UP
    /// signals to the host. Not in the diag line (its field set is pinned).
    pub net_rx: u32,
    pub net_dropped: u32,
    pub net_bad: u32,
    pub net_tx: u32,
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
