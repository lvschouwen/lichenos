//! The SDIO slave's two counters as the host sees them (`essl_sdio.c`): TOKEN_RDATA's 12-bit buffer counter (the
//! receive buffers the slave has armed, cumulative) and PKT_LEN's 20-bit byte counter (the bytes the slave queued for
//! the host, cumulative). The host keeps what it used of each; the difference, modulo the counter, is what is free
//! or waiting. Both are zeroed on both sides by a resync, never otherwise.

/// TOKEN_RDATA's counter is 12 bits.
pub const TOKEN_MOD: u32 = 1 << 12;
/// PKT_LEN is 20 bits.
pub const PKT_MOD: u32 = 1 << 20;

/// Slave buffers free: what it armed less what the host used, modulo the 12-bit counter.
pub const fn tx_free(latest: u32, sent: u32) -> u32 {
    latest.wrapping_add(TOKEN_MOD).wrapping_sub(sent % TOKEN_MOD) % TOKEN_MOD
}

/// Bytes waiting: what the slave queued less what the host read, modulo the 20-bit counter.
pub const fn rx_pending(latest: u32, got: u32) -> u32 {
    latest.wrapping_add(PKT_MOD).wrapping_sub(got % PKT_MOD) % PKT_MOD
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    sent: u32,
    latest_token: u32,
    got: u32,
    latest_len: u32,
}

impl Counters {
    pub const fn new() -> Self {
        Counters { sent: 0, latest_token: 0, got: 0, latest_len: 0 }
    }

    /// Resync step 6: the host's own counters start again at zero, as the slave's did.
    pub fn zero(&mut self) {
        *self = Counters::new();
    }

    /// A fresh TOKEN_RDATA reading (the 12-bit counter, already masked by the caller).
    pub fn seen_token(&mut self, latest: u32) {
        self.latest_token = latest % TOKEN_MOD;
    }

    /// A fresh PKT_LEN reading (the 20-bit counter).
    pub fn seen_len(&mut self, latest: u32) {
        self.latest_len = latest % PKT_MOD;
    }

    /// Receive buffers the slave has free for the host's frames, as of the last reading.
    pub fn free_buffers(&self) -> u32 {
        tx_free(self.latest_token, self.sent)
    }

    /// Bytes the slave has queued for the host, as of the last reading.
    pub fn waiting(&self) -> u32 {
        rx_pending(self.latest_len, self.got)
    }

    /// One frame of `len` bytes went to the slave: it costs `len.div_ceil(buffer)` buffers (one, the buffer is a whole
    /// frame).
    pub fn sent_frame(&mut self, buffers: u32) {
        self.sent = self.sent.wrapping_add(buffers) % TOKEN_MOD;
    }

    /// `len` bytes were read from the slave.
    pub fn got_bytes(&mut self, len: u32) {
        self.got = self.got.wrapping_add(len) % PKT_MOD;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_counters_wrap_at_their_widths() {
        assert_eq!(tx_free(3, 4090), 9);
        assert_eq!(tx_free(0, 0), 0);
        assert_eq!(tx_free(10, 0), 10);
        assert_eq!(rx_pending(5, PKT_MOD - 10), 15);
        assert_eq!(rx_pending(100, 100), 0);
    }

    #[test]
    fn the_host_side_follows_a_wrap() {
        let mut c = Counters::new();
        for _ in 0..5000 {
            c.seen_token((c.sent + 3) % TOKEN_MOD);
            assert_eq!(c.free_buffers(), 3);
            c.sent_frame(1);
        }
        let mut c = Counters::new();
        for _ in 0..2000 {
            c.seen_len((c.got + 1536) % PKT_MOD);
            assert_eq!(c.waiting(), 1536);
            c.got_bytes(1536);
        }
        c.zero();
        assert_eq!(c, Counters::new());
    }
}
