//! Transmit priority across the channels (#636). The link layer has per-channel credits and one shared window; this
//! says which ready channel goes next, so sustained Wi-Fi cannot starve LoRa, Bluetooth, the backlight or control.
//!
//! Order, highest first: control, backlight, lora, hci, wifi, net, diag ([`PRIORITY`]). Channel 6 (`Image`) is reserved
//! and never scheduled. Strict priority would starve diag behind a saturated Wi-Fi channel, so a channel that was
//! ready and sendable but passed over [`STARVE_LIMIT`] times in a row is served next, whatever its rank (control excepted:
//! it is never delayed). That frame
//! still has to pass the link's own gate (credit, and the window slot left over after the control reserve), so
//! the promotion can never take the control channel's reserved slot.
//!
//! Pure bookkeeping over a [`Link`]: it reads `Link::may_send` and changes nothing in the link.

use crate::frame::{Channel, CHANNELS};
use crate::link::Link;

/// Channels in transmit order, highest priority first. `Image` is absent on purpose.
pub const PRIORITY: [Channel; 7] =
    [Channel::Control, Channel::Backlight, Channel::Lora, Channel::Hci, Channel::Wifi, Channel::Net, Channel::Diag];

/// Consecutive passed-over picks after which a ready channel jumps the queue once.
pub const STARVE_LIMIT: u8 = 16;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Scheduler {
    /// Picks each channel was ready and sendable but not chosen (indexed by channel number).
    passed: [u8; CHANNELS],
}

impl Scheduler {
    pub const fn new() -> Scheduler {
        Scheduler { passed: [0; CHANNELS] }
    }

    /// Picks the channel to transmit on next. `ready` has bit n set when channel n has a frame queued. `None` when
    /// nothing queued can be sent now (no credit or window): wait for a frame from the peer, never drop.
    pub fn pick(&mut self, link: &Link, ready: u32) -> Option<Channel> {
        let sendable = |ch: Channel| ready & ch.cap() != 0 && link.may_send(ch);
        let ranked = || PRIORITY.iter().copied().filter(|c| sendable(*c));
        let top = ranked().next()?;
        // control is never delayed by aging; below it, a starved channel goes before the strict order
        let starved = ranked().find(|c| self.passed.get(c.index()).copied().unwrap_or(0) >= STARVE_LIMIT);
        let chosen = if top == Channel::Control { top } else { starved.unwrap_or(top) };
        for ch in PRIORITY {
            let (queued, can) = (ready & ch.cap() != 0, sendable(ch));
            if let Some(p) = self.passed.get_mut(ch.index()) {
                // a queued channel that is only blocked (credit, window) keeps its age: it is waiting, not served
                *p = if ch == chosen || !queued {
                    0
                } else if can {
                    p.saturating_add(1)
                } else {
                    *p
                };
            }
        }
        Some(chosen)
    }
}

// The scheduler is tested with a real pair of links in `link/tests.rs`, where the helpers live.
