//! The host session: resync, HELLO, then the link (#794). One [`Session`] owns the host `Link`, the counters, the two
//! frame buffers and the request slots; the kernel calls [`Session::poll`] every pass.
//!
//! **Resync before every HELLO** (`docs/c6-boot.md`, "Counter resync"):
//! 1. [`Phase::WaitReady`]: CCCR I/O Ready, no CMD53 in flight (nothing here is in flight between polls);
//! 2. [`Phase::Probe`]: read shared register 0 and the boot generation (registers 4..=7);
//! 3. send slave interrupt 0;
//! 4. [`Phase::Settle`]: until `RESYNC_WAIT_MS` (at least the contract's 20 ms), read both again every `BUS_POLL_MS`:
//!    the boot generation changed: the C6 rebooted, start again at step 1 against the new boot; register 0 changed with
//!    the generation unchanged: resynced; nothing changed: the interrupt was lost (a C6 that is still booting does not
//!    take it), start again at step 1;
//! 5. only then zero the host counters ([`Counters::zero`]) and send HELLO ([`Phase::SendHello`], [`Phase::Hello`]).
//!
//! Every failure (a bus error, a HELLO that is not answered, a refused handshake, a peer lost, a frame the host cannot
//! take, a transmit that finds no buffer for `STUCK_MS`) ends in step 1: the same procedure is the recovery for all.
#[cfg(feature = "bt")]
mod bt;
#[cfg(feature = "lora")]
mod lora;
use crate::counters::Counters;
use crate::{Wire, BL_REPLY, DIAG_ECHO_REPLY, DIAG_LINE, INTR_RESYNC, REG_GEN, REG_RESYNC};
#[cfg(feature = "bt")]
pub use bt::{BtCounts, BtSlots, HCI_MAX};
#[cfg(feature = "net")]
use lichen_link::net::{decode as net_decode, NetMsg, MAX_ETH};
use lichen_link::wifi::{Request as WifiRequest, Status as WifiStatus, BODY_MAX as WIFI_MAX, W_STATUS};
#[cfg(feature = "wifi-scan")]
use lichen_link::wifi::{ScanEntry, ScanPage, ScanStatus, SCAN_MAX_APS, W_SCAN_RESULT};
use lichen_link::{Channel, Config, Event, Link, Refusal, Role, SendError, State, HEADER_LEN, MAX_FRAME, MAX_PAYLOAD};
#[cfg(feature = "lora")]
pub use lora::{Heard, Slots, Sweep};

/// How long to wait for register 0 or the boot generation to change after the interrupt: the contract's 20 ms and
/// some margin for the polling interval.
pub const RESYNC_WAIT_MS: u32 = 30;
/// Minimum gap between two bus polls of an idle wait (resync reads, counter reads): the bus is not hammered.
pub const BUS_POLL_MS: u32 = 2;
/// A HELLO that is not answered in this long starts over (with a fresh nonce, after a resync).
pub const HELLO_MS: u32 = 1000;
/// Unanswered HELLOs before the HELLO form alternates (#899).
pub const COMPAT_AFTER: u8 = 2;
/// A host with a committed frame and no slave buffer, or with frames out and no ack, for this long starts over.
pub const STUCK_MS: u32 = 2000;
/// A pass of the link this long after the last one says nothing about the peer: what came in the meantime is still unread. The
/// C6 has at most 6 frames under way, one is read per pass, and the newest carries the right ack, so shorter pauses cannot
/// add up to [`STUCK_MS`].
pub const STALL_MS: u32 = 100;
/// After a bus error: this long before step 1 again.
pub const ERR_BACKOFF_MS: u32 = 10;
/// A burst is at most this many frames, and at most this many are written in one `poll` (the serve loop serves every
/// syscall: one pass of bus writes is bounded).
pub const BURST_MAX: u16 = 1000;
pub const BURST_PER_POLL: usize = 16;
/// The longest diag body a request carries (the kind byte included).
pub const DIAG_MAX: usize = 256;
/// What the session keeps of the device's diag line.
pub const LINE_MAX: usize = 1024;
const EVENTS: usize = 8;

/// The link the host offers: control, diag, backlight and the Wi-Fi channel's control bodies (#770). A device that does
/// not offer Wi-Fi (an older C6 image) leaves it out of the agreed caps, and the host never sends on it.
pub const fn host_config(build_id: u32) -> Config {
    // the Ethernet channel (#870, feature `net`): one frame slot to receive into, so one credit
    let net = if cfg!(feature = "net") { Channel::Net.cap() } else { 0 };
    // the LoRa channel (#637, feature `lora`): one credit: a heard frame keeps it until it is taken
    let lora = if cfg!(feature = "lora") { Channel::Lora.cap() } else { 0 };
    // Bluetooth (#873, feature `bt`): the switch and the HCI channel, one packet's slot
    let bt = if cfg!(feature = "bt") { Channel::Hci.cap() | lichen_link::CAP_BT } else { 0 };
    Config {
        caps: Channel::Control.cap()
            | Channel::Diag.cap()
            | Channel::Backlight.cap()
            | Channel::Wifi.cap()
            | net
            | lora
            | bt,
        required: Channel::Control.cap(),
        max_frame: MAX_FRAME as u16,
        window: 4,
        credits: [
            4,
            4,
            2,
            if cfg!(feature = "lora") { 1 } else { 0 },
            2,
            if cfg!(feature = "bt") { 1 } else { 0 },
            0,
            if cfg!(feature = "net") { 1 } else { 0 },
        ],
        build_id,
        heartbeat_ms: 1000,
        loss_ms: 5000,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Step 1.
    WaitReady,
    /// Step 2 (and 3: the interrupt goes out in the same pass).
    Probe,
    /// Step 4: waiting for the change.
    Settle {
        reg0: u8,
        boot_gen: u32,
        until: u32,
        next: u32,
    },
    /// Step 5: the counters are zero, HELLO waits for a slave buffer.
    SendHello {
        since: u32,
    },
    /// HELLO is out.
    Hello {
        since: u32,
    },
    Up,
    /// After a bus error.
    Backoff {
        until: u32,
    },
}

/// What happened, for the kernel to print. The texts (line, echo, backlight reply) stay in the session until the next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostEvent {
    /// Step 5 reached: register 0 moved and the boot generation did not.
    Resynced {
        boot_gen: u32,
    },
    /// The boot generation changed while resyncing: the C6 rebooted.
    Rebooted {
        boot_gen: u32,
    },
    Up {
        peer_build: u32,
    },
    Down(DownWhy),
    /// A device diag line (`Session::line`).
    Line,
    /// A diag echo reply (`Session::echo`).
    EchoReply,
    /// A backlight reply.
    Backlight([u8; 4]),
    /// The C6 station's status (#770).
    Wifi(WifiStatus),
    /// An Ethernet frame is waiting (`Session::net_take`), or the station is not up (NOT_UP, #870).
    NetFrame,
    NetNotUp,
    /// The LoRa channel (#637): a heard frame waits (`Session::lora_take`), the C6's answer to a frame (`LoraAck`: queued or
    /// refused; `LoraDone`: on air, with the airtime charged) and its meter's status.
    #[cfg(feature = "lora")]
    LoraRx,
    #[cfg(feature = "lora")]
    LoraAck {
        seq: u16,
        status: Result<(), lichen_link::lora::TxRefusal>,
    },
    #[cfg(feature = "lora")]
    LoraDone {
        seq: u16,
        airtime_us: u32,
    },
    #[cfg(feature = "lora")]
    LoraAirtime(lichen_link::lora::AirtimeStatus),
    /// The C6's radio parameters in force and whether the last PARAMS took (#936). The first one of a session also says the
    /// device knows parameters.
    #[cfg(feature = "lora")]
    LoraParams {
        status: Result<(), lichen_link::lora::ParamsRefusal>,
        params: lichen_link::lora::RadioParams,
    },
    /// A scan finished (`Session::scan`): `Done` with the list, or refused (`Busy` during a join, `Fault`).
    #[cfg(feature = "wifi-scan")]
    WifiScan(ScanStatus),
    /// The C6's Bluetooth controller: the answer to `Session::bt_switch`, and any later change (#873).
    #[cfg(feature = "bt")]
    Bt(lichen_link::BtState),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownWhy {
    Bus,
    PeerLost,
    HelloTimeout,
    Refused,
    BadFrame,
    Stuck,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReqError {
    /// The previous request of this kind has not left yet.
    Busy,
    TooLong,
}

/// Counters for the diag console (directive section 7), never reset.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub resyncs: u32,
    pub resync_timeouts: u32,
    pub reboots_seen: u32,
    pub bus_errors: u32,
    pub hello_sent: u32,
    /// Times the HELLO form switched between the full and the minor-2 contract after unanswered HELLOs (#899).
    pub compat_flips: u32,
    pub up: u32,
    pub down: u32,
    pub rx_frames: u32,
    pub tx_frames: u32,
    pub rx_refused: u32,
    pub bad_len: u32,
    pub token_stalls: u32,
    pub lines: u32,
    pub echo_replies: u32,
    pub bl_replies: u32,
    pub wifi_status: u32,
    /// Ethernet frames received into the slot, dropped for want of it, refused, and sent (#870).
    pub net_rx: u32,
    pub net_dropped: u32,
    pub net_bad: u32,
    pub net_tx: u32,
    /// LoRa bodies sent, heard frames kept, dropped for want of the slot, and refused (#637).
    pub lora_tx: u32,
    pub lora_rx: u32,
    pub lora_dropped: u32,
    pub lora_bad: u32,
    pub bad_kind_rx: u32,
    pub burst_frames: u32,
}

/// What the device sent that the kernel prints: the texts stay until the next, the events queue (oldest first).
struct Results {
    line: [u8; LINE_MAX],
    line_len: usize,
    echo: [u8; DIAG_MAX],
    echo_len: usize,
    events: [Option<HostEvent>; EVENTS],
    head: usize,
    count: usize,
    lost: u32,
}

/// What `Results::keep` made of a data frame.
enum Kept {
    Line,
    Echo,
    Backlight,
    Wifi,
    Other,
}

impl Results {
    /// `new` in place (see `Session::init_in_place`).
    ///
    /// # Safety
    /// `dst` is valid for writes and aligned; every field is written.
    #[allow(unsafe_code)]
    unsafe fn init_in_place(dst: *mut Results) {
        unsafe {
            use core::ptr::addr_of_mut as f;
            f!((*dst).line).write_bytes(0, 1);
            f!((*dst).line_len).write(0);
            f!((*dst).echo).write_bytes(0, 1);
            f!((*dst).echo_len).write(0);
            let ev = f!((*dst).events) as *mut Option<HostEvent>;
            for i in 0..EVENTS {
                ev.add(i).write(None);
            }
            f!((*dst).head).write(0);
            f!((*dst).count).write(0);
            f!((*dst).lost).write(0);
        }
    }

    const fn new() -> Self {
        Results {
            line: [0; LINE_MAX],
            line_len: 0,
            echo: [0; DIAG_MAX],
            echo_len: 0,
            events: [None; EVENTS],
            head: 0,
            count: 0,
            lost: 0,
        }
    }

    fn push(&mut self, e: HostEvent) {
        if self.count >= EVENTS {
            self.lost = self.lost.saturating_add(1);
            return;
        }
        let at = self.head.wrapping_add(self.count) % EVENTS;
        if let Some(s) = self.events.get_mut(at) {
            *s = Some(e);
            self.count = self.count.saturating_add(1);
        }
    }

    fn pop(&mut self) -> Option<HostEvent> {
        if self.count == 0 {
            return None;
        }
        let e = self.events.get_mut(self.head)?.take();
        self.head = self.head.wrapping_add(1) % EVENTS;
        self.count = self.count.saturating_sub(1);
        e
    }

    /// Keep what a data frame carries (a diag line or echo reply, a backlight reply); anything else is `Other`.
    fn keep(&mut self, ch: Channel, body: &[u8]) -> Kept {
        let (kind, rest) = body.split_first().map_or((0, &[][..]), |(k, r)| (*k, r));
        match (ch, kind) {
            (Channel::Diag, DIAG_LINE) => {
                self.line_len = copy_into(&mut self.line, rest);
                self.push(HostEvent::Line);
                Kept::Line
            }
            (Channel::Diag, DIAG_ECHO_REPLY) => {
                self.echo_len = copy_into(&mut self.echo, rest);
                self.push(HostEvent::EchoReply);
                Kept::Echo
            }
            (Channel::Backlight, k) if k & BL_REPLY != 0 && body.len() == 4 => {
                let mut r = [0u8; 4];
                r.copy_from_slice(body);
                self.push(HostEvent::Backlight(r));
                Kept::Backlight
            }
            (Channel::Wifi, W_STATUS) => match WifiStatus::decode(body) {
                Some(st) => {
                    self.push(HostEvent::Wifi(st));
                    Kept::Wifi
                }
                None => Kept::Other,
            },
            _ => Kept::Other,
        }
    }
}

/// Copy as much of `src` as fits; the length kept.
fn copy_into(dst: &mut [u8], src: &[u8]) -> usize {
    let n = src.len().min(dst.len());
    if let (Some(d), Some(s)) = (dst.get_mut(..n), src.get(..n)) {
        d.copy_from_slice(s);
    }
    n
}

impl Stats {
    pub const fn new() -> Self {
        Stats {
            resyncs: 0,
            resync_timeouts: 0,
            reboots_seen: 0,
            bus_errors: 0,
            hello_sent: 0,
            compat_flips: 0,
            up: 0,
            down: 0,
            rx_frames: 0,
            tx_frames: 0,
            rx_refused: 0,
            bad_len: 0,
            token_stalls: 0,
            lines: 0,
            echo_replies: 0,
            bl_replies: 0,
            wifi_status: 0,
            net_rx: 0,
            net_dropped: 0,
            net_bad: 0,
            net_tx: 0,
            lora_tx: 0,
            lora_rx: 0,
            lora_dropped: 0,
            lora_bad: 0,
            bad_kind_rx: 0,
            burst_frames: 0,
        }
    }
}

pub struct Session {
    link: Link,
    phase: Phase,
    ctr: Counters,
    stats: Stats,
    hello_misses: u8,
    /// The C6 boot generation of the last resync: a different one is another boot, maybe another image.
    seen_gen: Option<u32>,
    /// A compat link was already restarted as a full one in this boot (a device cannot flip-flop the session).
    bounced: bool,
    /// The session on the compat HELLO is with a device that speaks the full contract: when it ends, start full again.
    compat_current: bool,
    nonce: u32,
    /// The frame in `tx` (`out_len` bytes) is committed in the link and waits for a slave buffer.
    tx: [u8; MAX_FRAME],
    out_len: usize,
    out_since: u32,
    /// Our last frame the peer has acked, and since when that has not moved with later ones out.
    acked: u32,
    acked_since: u32,
    /// When the acks were last looked at.
    acks_seen: u32,
    /// Length of the last SESSION frame written (never HELLO), for the burst; 0 until one was sent in this session.
    last_len: usize,
    rx: [u8; MAX_FRAME],
    diag: [u8; DIAG_MAX],
    diag_len: usize,
    bl: [u8; 4],
    bl_len: usize,
    /// The Wi-Fi body waiting for its credit (a JOIN carries the network's secret: cleared once sent).
    wifi: [u8; WIFI_MAX],
    wifi_len: usize,
    burst: u16,
    res: Results,
    last_poll: u32,
    /// The Ethernet channel (#870): one frame waiting to go to the C6, one received and waiting to be taken.
    #[cfg(feature = "net")]
    net_tx: [u8; MAX_ETH],
    #[cfg(feature = "net")]
    net_tx_len: usize,
    #[cfg(feature = "net")]
    net_rx: [u8; MAX_ETH],
    #[cfg(feature = "net")]
    net_rx_len: usize,
    /// The LoRa channel's frame slots, in the kernel's PSRAM (`lora_attach`): a few bytes here, not 0.5 KB of SRAM.
    #[cfg(feature = "lora")]
    lora: Option<&'static mut lora::Slots>,
    /// What this session's device said of parameters and sweeps while there are no slots yet (`lora_attach` hands it on).
    #[cfg(feature = "lora")]
    lora_early: lora::Early,
    /// Bluetooth's slots, in the kernel's PSRAM too (`bt_attach`).
    #[cfg(feature = "bt")]
    bt: Option<&'static BtSlots>,
    #[cfg(feature = "wifi-scan")]
    scan_ask: bool,
    #[cfg(feature = "wifi-scan")]
    scan: ScanList,
}

/// The networks of the scan being received, assembled from its pages.
#[cfg(feature = "wifi-scan")]
pub struct ScanList {
    entries: [Option<ScanEntry>; SCAN_MAX_APS],
    n: usize,
    pages: u8,
    next: u8,
}

#[cfg(feature = "wifi-scan")]
impl ScanList {
    /// `new` in place (see `Session::init_in_place`).
    ///
    /// # Safety
    /// `dst` is valid for writes and aligned; every field is written.
    #[allow(unsafe_code)]
    unsafe fn init_in_place(dst: *mut ScanList) {
        unsafe {
            use core::ptr::addr_of_mut as f;
            let e = f!((*dst).entries) as *mut Option<ScanEntry>;
            for i in 0..SCAN_MAX_APS {
                e.add(i).write(None);
            }
            f!((*dst).n).write(0);
            f!((*dst).pages).write(0);
            f!((*dst).next).write(0);
        }
    }

    const fn new() -> Self {
        ScanList { entries: [None; SCAN_MAX_APS], n: 0, pages: 0, next: 0 }
    }

    /// Forgets the list in place: the entries past `n` are never read, and a fresh `ScanList` built by value would put
    /// its whole array on the kernel's stack (4.5 KB, over core 0's 16 KB with the cold link entry's frame).
    fn reset(&mut self) {
        self.n = 0;
        self.pages = 0;
        self.next = 0;
    }

    pub fn iter(&self) -> impl Iterator<Item = &ScanEntry> {
        self.entries.iter().take(self.n).flatten()
    }

    pub fn len(&self) -> usize {
        self.n
    }

    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    /// Takes one page; the scan's end when it was the last (or a refusal).
    fn add(&mut self, p: &ScanPage) -> Option<ScanStatus> {
        if p.status != ScanStatus::Done {
            self.reset();
            return Some(p.status);
        }
        // pages come in order: a page that is not the next starts the list over from it only when it is page 0
        if p.page == 0 {
            self.reset();
            self.pages = p.pages;
        } else if p.page != self.next || p.pages != self.pages {
            self.reset();
            return None;
        }
        for e in p.entries() {
            if let Some(slot) = self.entries.get_mut(self.n) {
                *slot = Some(*e);
                self.n = self.n.saturating_add(1);
            }
        }
        self.next = p.page.saturating_add(1);
        (self.next >= self.pages).then_some(ScanStatus::Done)
    }
}

impl Session {
    /// `new`, written field by field into `dst`: a `Session` is several KB of buffers, and one built by value is a frame
    /// on the caller's stack (the kernel's cold link entry runs on core 0's 16 KB, stack-depth check). Keep it in step
    /// with `new` (the test `init_in_place_matches_new` compares them).
    ///
    /// # Safety
    /// `dst` must be valid for writes and suitably aligned; the session is initialised on return.
    #[allow(unsafe_code)]
    pub unsafe fn init_in_place(dst: *mut Session, build_id: u32) {
        unsafe {
            use core::ptr::addr_of_mut as f;
            f!((*dst).link).write(Link::new(Role::Host, host_config(build_id)));
            f!((*dst).phase).write(Phase::WaitReady);
            f!((*dst).ctr).write(Counters::new());
            f!((*dst).stats).write(Stats::new());
            f!((*dst).hello_misses).write(0);
            f!((*dst).seen_gen).write(None);
            f!((*dst).bounced).write(false);
            f!((*dst).compat_current).write(false);
            f!((*dst).nonce).write(0);
            f!((*dst).tx).write_bytes(0, 1);
            f!((*dst).out_len).write(0);
            f!((*dst).out_since).write(0);
            f!((*dst).acked).write(0);
            f!((*dst).acked_since).write(0);
            f!((*dst).acks_seen).write(0);
            f!((*dst).last_len).write(0);
            f!((*dst).rx).write_bytes(0, 1);
            f!((*dst).diag).write_bytes(0, 1);
            f!((*dst).diag_len).write(0);
            f!((*dst).bl).write([0; 4]);
            f!((*dst).bl_len).write(0);
            f!((*dst).wifi).write_bytes(0, 1);
            f!((*dst).wifi_len).write(0);
            f!((*dst).burst).write(0);
            Results::init_in_place(f!((*dst).res));
            f!((*dst).last_poll).write(0);
            #[cfg(feature = "net")]
            {
                f!((*dst).net_tx).write_bytes(0, 1);
                f!((*dst).net_tx_len).write(0);
                f!((*dst).net_rx).write_bytes(0, 1);
                f!((*dst).net_rx_len).write(0);
            }
            #[cfg(feature = "lora")]
            f!((*dst).lora).write(None);
            #[cfg(feature = "lora")]
            f!((*dst).lora_early).write(lora::Early::NONE);
            #[cfg(feature = "bt")]
            f!((*dst).bt).write(None);
            #[cfg(feature = "wifi-scan")]
            {
                f!((*dst).scan_ask).write(false);
                ScanList::init_in_place(f!((*dst).scan));
            }
        }
    }

    pub const fn new(build_id: u32) -> Self {
        Session {
            link: Link::new(Role::Host, host_config(build_id)),
            phase: Phase::WaitReady,
            ctr: Counters::new(),
            stats: Stats::new(),
            hello_misses: 0,
            seen_gen: None,
            bounced: false,
            compat_current: false,
            nonce: 0,
            tx: [0; MAX_FRAME],
            out_len: 0,
            out_since: 0,
            acked: 0,
            acked_since: 0,
            acks_seen: 0,
            last_len: 0,
            rx: [0; MAX_FRAME],
            diag: [0; DIAG_MAX],
            diag_len: 0,
            bl: [0; 4],
            bl_len: 0,
            wifi: [0; WIFI_MAX],
            wifi_len: 0,
            burst: 0,
            res: Results::new(),
            last_poll: 0,
            #[cfg(feature = "net")]
            net_tx: [0; MAX_ETH],
            #[cfg(feature = "net")]
            net_tx_len: 0,
            #[cfg(feature = "net")]
            net_rx: [0; MAX_ETH],
            #[cfg(feature = "net")]
            net_rx_len: 0,
            #[cfg(feature = "lora")]
            lora: None,
            #[cfg(feature = "lora")]
            lora_early: lora::Early::NONE,
            #[cfg(feature = "bt")]
            bt: None,
            #[cfg(feature = "wifi-scan")]
            scan_ask: false,
            #[cfg(feature = "wifi-scan")]
            scan: ScanList::new(),
        }
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }
    pub fn stats(&self) -> &Stats {
        &self.stats
    }
    pub fn link(&self) -> &Link {
        &self.link
    }
    pub fn counters(&self) -> &Counters {
        &self.ctr
    }
    pub fn is_up(&self) -> bool {
        self.phase == Phase::Up && self.link.state() == State::Up
    }
    /// The device's last diag line (text, no newline).
    pub fn line(&self) -> &[u8] {
        self.res.line.get(..self.res.line_len).unwrap_or(&[])
    }
    /// The last echo reply's bytes (without the kind).
    pub fn echo(&self) -> &[u8] {
        self.res.echo.get(..self.res.echo_len).unwrap_or(&[])
    }

    /// The oldest event not yet taken.
    pub fn pop_event(&mut self) -> Option<HostEvent> {
        self.res.pop()
    }

    fn event(&mut self, e: HostEvent) {
        self.res.push(e);
    }

    /// A diag body of `kind` and `body` (any kind: the device refuses and counts the ones it does not accept; the host
    /// only sends 2 in service).
    pub fn request_diag(&mut self, kind: u8, body: &[u8]) -> Result<(), ReqError> {
        if self.diag_len != 0 {
            return Err(ReqError::Busy);
        }
        let n = body.len().checked_add(1).filter(|n| *n <= DIAG_MAX).ok_or(ReqError::TooLong)?;
        self.diag.fill(0);
        if let Some(k) = self.diag.first_mut() {
            *k = kind;
        }
        if let Some(d) = self.diag.get_mut(1..n) {
            d.copy_from_slice(body);
        }
        self.diag_len = n;
        Ok(())
    }

    /// A backlight request body (`[BL_SET, display, keyboard]` or `[BL_GET]`).
    pub fn request_backlight(&mut self, body: &[u8]) -> Result<(), ReqError> {
        if self.bl_len != 0 {
            return Err(ReqError::Busy);
        }
        let d = self.bl.get_mut(..body.len()).ok_or(ReqError::TooLong)?;
        d.copy_from_slice(body);
        self.bl_len = body.len();
        Ok(())
    }

    /// A Wi-Fi request. JOIN and LEAVE are the wanted state, so a newer request replaces one not yet sent. It goes out
    /// only in a session whose device agreed to the Wi-Fi channel ([`Session::wifi_on`]); otherwise it is dropped.
    pub fn request_wifi(&mut self, r: &WifiRequest) -> Result<(), ReqError> {
        self.wifi.fill(0);
        self.wifi_len = r.encode(&mut self.wifi).ok_or(ReqError::TooLong)?;
        Ok(())
    }

    /// The device agreed to the Wi-Fi channel in this session (an older C6 image does not).
    pub fn wifi_on(&self) -> bool {
        self.link.caps() & Channel::Wifi.cap() != 0
    }

    /// Asks the C6 for a scan (#871); the answer is a `HostEvent::WifiScan` and `scan()`. `Busy` while the last ask has not left.
    /// A scan replaces nothing the Wi-Fi request slot holds (a pending JOIN stays).
    #[cfg(feature = "wifi-scan")]
    pub fn request_scan(&mut self) -> Result<(), ReqError> {
        if self.scan_ask {
            return Err(ReqError::Busy);
        }
        self.scan_ask = true;
        self.scan.reset();
        Ok(())
    }

    /// Drops a scan still waiting to leave: the owner switched Wi-Fi off (#952), and a scan transmits.
    #[cfg(feature = "wifi-scan")]
    pub fn drop_scan(&mut self) {
        self.scan_ask = false;
    }

    /// The networks of the last finished scan.
    #[cfg(feature = "wifi-scan")]
    pub fn scan(&self) -> &ScanList {
        &self.scan
    }

    /// The device agreed to the Ethernet channel in this session.
    #[cfg(feature = "net")]
    pub fn net_on(&self) -> bool {
        self.link.caps() & Channel::Net.cap() != 0
    }

    /// An Ethernet frame for the C6's station (14..=1514 bytes). `Busy` while the previous one has not left; it goes out only
    /// in a session whose device agreed to the channel, otherwise it is dropped.
    #[cfg(feature = "net")]
    pub fn net_send(&mut self, frame: &[u8]) -> Result<(), ReqError> {
        if lichen_link::net::check_frame(frame).is_err() {
            return Err(ReqError::TooLong);
        }
        if self.net_tx_len != 0 {
            return Err(ReqError::Busy);
        }
        let d = self.net_tx.get_mut(..frame.len()).ok_or(ReqError::TooLong)?;
        d.copy_from_slice(frame);
        self.net_tx_len = frame.len();
        Ok(())
    }

    /// Drops a frame still waiting to leave: the owner switched Wi-Fi off (#952).
    #[cfg(feature = "net")]
    pub fn drop_net_tx(&mut self) {
        self.net_tx_len = 0;
    }

    /// The Ethernet frame the C6 sent, if one waits. `net_release` frees the slot and returns the credit.
    #[cfg(feature = "net")]
    pub fn net_take(&self) -> Option<&[u8]> {
        (self.net_rx_len != 0).then(|| self.net_rx.get(..self.net_rx_len)).flatten()
    }

    #[cfg(feature = "net")]
    pub fn net_release(&mut self) {
        if self.net_rx_len != 0 {
            self.net_rx_len = 0;
            let _ = self.link.grant(Channel::Net, 1);
        }
    }

    /// Replay the last frame written, `n` times back to back as fast as slave buffers allow: duplicates the device
    /// refuses and counts, each costing a receive buffer, to drain the ring (#736 rev-M2 row). Only while up.
    pub fn request_burst(&mut self, n: u16) {
        if self.is_up() && self.last_len != 0 {
            self.burst = n.min(BURST_MAX);
        }
    }

    /// One pass. `now` is the ms clock (wrapping), `entropy` a fresh random value for the nonce.
    pub fn poll<W: Wire>(&mut self, w: &mut W, now: u32, entropy: u32) {
        self.nonce = entropy;
        let r = match self.phase {
            Phase::WaitReady => self.wait_ready(w, now),
            Phase::Probe => self.probe(w, now),
            Phase::Settle { reg0, boot_gen, until, next } => self.settle(w, now, (reg0, boot_gen, until, next)),
            Phase::SendHello { since } => self.send_hello(w, now, since),
            Phase::Hello { since } => self.hello(w, now, since),
            Phase::Up => self.up(w, now),
            Phase::Backoff { until } => {
                if time_reached(now, until) {
                    self.phase = Phase::WaitReady;
                }
                Ok(())
            }
        };
        if r.is_err() {
            self.stats.bus_errors = self.stats.bus_errors.saturating_add(1);
            self.fail(now, DownWhy::Bus, Some(ERR_BACKOFF_MS));
        }
    }

    /// Back to step 1 (after `backoff` ms when given): the link is void, the committed frame and the burst are gone.
    fn fail(&mut self, now: u32, why: DownWhy, backoff: Option<u32>) {
        if self.phase == Phase::Up || matches!(self.phase, Phase::Hello { .. } | Phase::SendHello { .. }) {
            self.stats.down = self.stats.down.saturating_add(1);
            self.event(HostEvent::Down(why));
        }
        // a compat session with a device that speaks the full contract ends: the next HELLO is the full one again, so
        // the minor-2 channels do not outlive the session that needed them (review-770 M2)
        if self.compat_current {
            self.compat_current = false;
            self.link.set_compat(false);
        }
        self.link.link_lost();
        // a frame the service already reported refused (link down) must not go out after a re-link
        #[cfg(feature = "lora")]
        self.lora_reset();
        #[cfg(feature = "bt")]
        self.bt_reset();
        self.drop_waiting();
        self.out_len = 0;
        self.burst = 0;
        self.last_len = 0;
        self.phase = match backoff {
            Some(ms) => Phase::Backoff { until: now.wrapping_add(ms) },
            None => Phase::WaitReady,
        };
    }

    /// What waited for a lost link does not go out on the next one: the kernel says what it wants again at every link-up.
    fn drop_waiting(&mut self) {
        self.wifi.fill(0);
        self.wifi_len = 0;
        #[cfg(feature = "wifi-scan")]
        self.drop_scan();
        #[cfg(feature = "net")]
        self.drop_net_tx();
    }

    fn due(&mut self, now: u32) -> bool {
        if now.wrapping_sub(self.last_poll) >= BUS_POLL_MS {
            self.last_poll = now;
            true
        } else {
            false
        }
    }

    fn wait_ready<W: Wire>(&mut self, w: &mut W, now: u32) -> Result<(), W::Err> {
        if !self.due(now) {
            return Ok(());
        }
        if w.io_ready()? {
            self.phase = Phase::Probe;
        }
        Ok(())
    }

    fn read_regs<W: Wire>(w: &mut W) -> Result<(u8, u32), W::Err> {
        let reg0 = w.read_conf(REG_RESYNC)?;
        let mut g = [0u8; 4];
        for (i, b) in g.iter_mut().enumerate() {
            *b = w.read_conf(REG_GEN.wrapping_add(i as u32))?;
        }
        Ok((reg0, u32::from_le_bytes(g)))
    }

    fn probe<W: Wire>(&mut self, w: &mut W, now: u32) -> Result<(), W::Err> {
        let (reg0, boot_gen) = Self::read_regs(w)?;
        if self.seen_gen != Some(boot_gen) {
            // a new boot may be another image: the full contract first (a replaced C6 never stays on the compat form)
            self.seen_gen = Some(boot_gen);
            self.hello_misses = 0;
            self.bounced = false;
            self.compat_current = false;
            self.link.set_compat(false);
        }
        w.send_slave_intr(INTR_RESYNC)?;
        self.stats.resyncs = self.stats.resyncs.saturating_add(1);
        self.last_poll = now;
        self.phase = Phase::Settle { reg0, boot_gen, until: now.wrapping_add(RESYNC_WAIT_MS), next: now };
        Ok(())
    }

    fn settle<W: Wire>(&mut self, w: &mut W, now: u32, s: (u8, u32, u32, u32)) -> Result<(), W::Err> {
        let (reg0, boot_gen, until, next) = s;
        if !time_reached(now, next) {
            return Ok(());
        }
        let (r, g) = Self::read_regs(w)?;
        if g != boot_gen {
            self.stats.reboots_seen = self.stats.reboots_seen.saturating_add(1);
            // a rebooted C6 may be another image: try the full contract first
            self.hello_misses = 0;
            self.link.set_compat(false);
            self.event(HostEvent::Rebooted { boot_gen: g });
            self.phase = Phase::WaitReady;
        } else if r != reg0 {
            self.ctr.zero();
            self.event(HostEvent::Resynced { boot_gen: g });
            self.phase = Phase::SendHello { since: now };
        } else if time_reached(now, until) {
            self.stats.resync_timeouts = self.stats.resync_timeouts.saturating_add(1);
            self.phase = Phase::WaitReady;
        } else {
            self.phase = Phase::Settle { reg0, boot_gen, until, next: now.wrapping_add(BUS_POLL_MS) };
        }
        Ok(())
    }

    /// A slave buffer for one frame: the cached count first, one counter read when it says none.
    fn buffer_free<W: Wire>(&mut self, w: &mut W) -> Result<bool, W::Err> {
        if self.ctr.free_buffers() == 0 {
            let t = w.read_token()?;
            self.ctr.seen_token(t);
        }
        if self.ctr.free_buffers() == 0 {
            self.stats.token_stalls = self.stats.token_stalls.saturating_add(1);
            return Ok(false);
        }
        Ok(true)
    }

    fn write_out<W: Wire>(&mut self, w: &mut W, len: usize) -> Result<(), W::Err> {
        let f = self.tx.get(..len).unwrap_or(&[]);
        w.write_packet(f)?;
        self.ctr.sent_frame(1);
        self.last_len = len;
        self.stats.tx_frames = self.stats.tx_frames.saturating_add(1);
        Ok(())
    }

    /// A device that predates minor 3 drops the longer HELLO without a word (#899), and an old `c6rec` in flash is not
    /// rewritten while its fw_id is unchanged: after [`COMPAT_AFTER`] unanswered HELLOs the form alternates between the
    /// minor-2 contract and the full one, so either generation of device is reached and neither has to be configured.
    fn hello_unanswered(&mut self) {
        self.hello_misses = self.hello_misses.saturating_add(1);
        if self.hello_misses >= COMPAT_AFTER {
            self.hello_misses = 0;
            let on = !self.link.compat();
            self.link.set_compat(on);
            self.stats.compat_flips = self.stats.compat_flips.saturating_add(1);
        }
    }

    #[cfg(test)]
    pub(crate) fn tracking_for_test(&self) -> (u8, Option<u32>, bool, bool) {
        (self.hello_misses, self.seen_gen, self.bounced, self.compat_current)
    }

    #[cfg(test)]
    pub(crate) fn force_compat_for_test(&mut self) {
        self.link.set_compat(true);
    }

    /// Whether the next HELLO is the minor-2 form (a device that predates minor 3 was assumed).
    pub fn compat(&self) -> bool {
        self.link.compat()
    }

    fn send_hello<W: Wire>(&mut self, w: &mut W, now: u32, since: u32) -> Result<(), W::Err> {
        if now.wrapping_sub(since) >= HELLO_MS {
            self.fail(now, DownWhy::HelloTimeout, None);
            return Ok(());
        }
        if !self.due(now) || !self.buffer_free(w)? {
            return Ok(());
        }
        match self.link.start(self.nonce, &mut self.tx) {
            Ok(n) => {
                self.write_out(w, n)?;
                // HELLO is a handshake frame, never replayed by a burst
                self.last_len = 0;
                self.stats.hello_sent = self.stats.hello_sent.saturating_add(1);
                self.phase = Phase::Hello { since: now };
            }
            Err(_) => self.fail(now, DownWhy::BadFrame, None),
        }
        Ok(())
    }

    fn hello<W: Wire>(&mut self, w: &mut W, now: u32, since: u32) -> Result<(), W::Err> {
        if now.wrapping_sub(since) >= HELLO_MS {
            self.hello_unanswered();
            self.fail(now, DownWhy::HelloTimeout, None);
            return Ok(());
        }
        self.receive(w, now)
    }

    fn up<W: Wire>(&mut self, w: &mut W, now: u32) -> Result<(), W::Err> {
        if self.out_len != 0 && !self.flush(w, now)? {
            return Ok(());
        }
        if self.tick(now) {
            return self.flush(w, now).map(|_| ());
        }
        if self.phase != Phase::Up {
            return Ok(());
        }
        self.receive(w, now)?;
        self.watch_acks(now);
        if self.phase != Phase::Up || self.out_len != 0 {
            return Ok(());
        }
        self.transmit(w, now)
    }

    /// A frame that did not reach the peer whole is never acked, nor is any after it: start over while the peer still holds
    /// what the last session asked for (the C6 keeps the station for its silence limit). Only time in which this end was
    /// looking counts.
    fn watch_acks(&mut self, now: u32) {
        let (acked, out) = self.link.acks();
        let stalled = now.wrapping_sub(self.acks_seen) >= STALL_MS;
        self.acks_seen = now;
        if out == 0 || acked != self.acked || stalled {
            (self.acked, self.acked_since) = (acked, now);
        } else if self.phase == Phase::Up && now.wrapping_sub(self.acked_since) >= STUCK_MS {
            self.fail(now, DownWhy::Stuck, None);
        }
    }

    /// The link's timers: a heartbeat to send, or the peer lost. True when a frame is committed.
    fn tick(&mut self, now: u32) -> bool {
        if self.out_len != 0 {
            return false;
        }
        match self.link.tick(now, &mut self.tx) {
            Ok(Some(rx)) if rx.event == Event::PeerLost => {
                self.fail(now, DownWhy::PeerLost, None);
                false
            }
            Ok(Some(rx)) if rx.reply != 0 => {
                self.out_len = rx.reply;
                self.out_since = now;
                true
            }
            _ => false,
        }
    }

    /// Write the committed frame when a slave buffer is free. False: still waiting (or the session was restarted).
    fn flush<W: Wire>(&mut self, w: &mut W, now: u32) -> Result<bool, W::Err> {
        if self.out_len == 0 {
            return Ok(true);
        }
        if !self.buffer_free(w)? {
            if now.wrapping_sub(self.out_since) >= STUCK_MS {
                self.fail(now, DownWhy::Stuck, None);
            }
            return Ok(false);
        }
        let n = self.out_len;
        self.out_len = 0;
        self.write_out(w, n)?;
        Ok(true)
    }

    fn commit(&mut self, n: usize, now: u32) {
        self.out_len = n;
        self.out_since = now;
    }

    /// One frame from the slave, when it has queued one. Only with nothing committed (a reply needs the buffer).
    fn receive<W: Wire>(&mut self, w: &mut W, now: u32) -> Result<(), W::Err> {
        if self.out_len != 0 || !self.due(now) {
            return Ok(());
        }
        let latest = w.read_pkt_len()?;
        self.ctr.seen_len(latest);
        let n = self.ctr.waiting() as usize;
        if n == 0 {
            return Ok(());
        }
        if !(HEADER_LEN..=MAX_FRAME).contains(&n) {
            self.stats.bad_len = self.stats.bad_len.saturating_add(1);
            self.fail(now, DownWhy::BadFrame, None);
            return Ok(());
        }
        let Some(buf) = self.rx.get_mut(..n) else { return Ok(()) };
        w.read_packet(buf)?;
        self.ctr.got_bytes(n as u32);
        self.stats.rx_frames = self.stats.rx_frames.saturating_add(1);
        self.on_rx(n, now);
        Ok(())
    }

    fn on_rx(&mut self, n: usize, now: u32) {
        let Some(bytes) = self.rx.get(..n) else { return };
        let rx = match self.link.on_frame(bytes, &mut self.tx) {
            Ok(rx) => rx,
            Err(r) => {
                self.stats.rx_refused = self.stats.rx_refused.saturating_add(1);
                // nothing fills a hole in the sequence: every later frame would be refused too
                if r == Refusal::Gap {
                    self.fail(now, DownWhy::BadFrame, None);
                }
                return;
            }
        };
        if rx.reply != 0 {
            self.out_len = rx.reply;
            self.out_since = now;
        }
        match rx.event {
            Event::Up(e) if self.link.compat() && !self.bounced && e.peer_minor >= lichen_link::MINOR_NET => {
                // a current device that merely missed the first HELLOs: do not stay on the minor-2 channels
                self.link.set_compat(false);
                self.bounced = true;
                self.hello_misses = 0;
                self.fail(now, DownWhy::Refused, None);
            }
            Event::Up(e) => {
                self.compat_current = self.link.compat() && e.peer_minor >= lichen_link::MINOR_NET;
                if !self.link.compat() {
                    // a full-contract link is up: a later silent episode may bounce a compat answer once more
                    self.bounced = false;
                }
                self.stats.up = self.stats.up.saturating_add(1);
                self.hello_misses = 0;
                self.phase = Phase::Up;
                #[cfg(feature = "bt")]
                self.bt_up();
                self.event(HostEvent::Up { peer_build: e.peer_build });
            }
            Event::Refused { .. } => self.fail(now, DownWhy::Refused, None),
            #[cfg(feature = "net")]
            Event::Data { channel: Channel::Net, payload } => match net_decode(payload) {
                Ok(NetMsg::Frame(f)) if self.net_rx_len == 0 => {
                    if let Some(d) = self.net_rx.get_mut(..f.len()) {
                        d.copy_from_slice(f);
                        self.net_rx_len = f.len();
                        self.stats.net_rx = self.stats.net_rx.saturating_add(1);
                        self.res.push(HostEvent::NetFrame);
                    }
                    // the credit goes back when the frame is taken (`net_release`): one slot, one credit
                }
                Ok(NetMsg::Frame(_)) => {
                    self.stats.net_dropped = self.stats.net_dropped.saturating_add(1);
                    let _ = self.link.grant(Channel::Net, 1);
                }
                Ok(NetMsg::NotUp) => {
                    self.res.push(HostEvent::NetNotUp);
                    let _ = self.link.grant(Channel::Net, 1);
                }
                Err(_) => {
                    self.stats.net_bad = self.stats.net_bad.saturating_add(1);
                    let _ = self.link.grant(Channel::Net, 1);
                }
            },
            #[cfg(feature = "lora")]
            Event::Data { channel: Channel::Lora, payload } => {
                // field by field: `payload` borrows the receive buffer
                if lora::on_body(
                    self.lora.as_deref_mut(),
                    &mut self.lora_early,
                    &mut self.stats,
                    &mut self.res,
                    payload,
                ) {
                    let _ = self.link.grant(Channel::Lora, 1);
                }
            }
            #[cfg(feature = "bt")]
            Event::Data { channel: Channel::Hci, payload } => {
                if Self::bt_received(self.bt, payload) {
                    let _ = self.link.grant(Channel::Hci, 1);
                }
            }
            #[cfg(feature = "wifi-scan")]
            Event::Data { channel: Channel::Wifi, payload } if payload.first() == Some(&W_SCAN_RESULT) => {
                match ScanPage::decode(payload) {
                    Some(p) => {
                        if let Some(st) = self.scan.add(&p) {
                            self.res.push(HostEvent::WifiScan(st));
                        }
                    }
                    None => self.stats.bad_kind_rx = self.stats.bad_kind_rx.saturating_add(1),
                }
                let _ = self.link.grant(Channel::Wifi, 1);
            }
            Event::Data { channel, payload } => {
                // the receive buffer is free once its payload is kept: the credit goes back at once
                match self.res.keep(channel, payload) {
                    Kept::Line => self.stats.lines = self.stats.lines.saturating_add(1),
                    Kept::Echo => self.stats.echo_replies = self.stats.echo_replies.saturating_add(1),
                    Kept::Backlight => self.stats.bl_replies = self.stats.bl_replies.saturating_add(1),
                    Kept::Wifi => self.stats.wifi_status = self.stats.wifi_status.saturating_add(1),
                    Kept::Other => self.stats.bad_kind_rx = self.stats.bad_kind_rx.saturating_add(1),
                }
                let _ = self.link.grant(channel, 1);
            }
            Event::Control(_c) => {
                #[cfg(feature = "bt")]
                if let lichen_link::msg::Control::BtState(s) = _c {
                    self.res.push(HostEvent::Bt(s));
                }
                let _ = self.link.grant(Channel::Control, 1);
            }
            Event::Ack | Event::PeerLost => {}
        }
    }

    /// Build the next frame when something wants out: a request, then a carrier for an ack or credit, then the burst.
    fn transmit<W: Wire>(&mut self, w: &mut W, now: u32) -> Result<(), W::Err> {
        if self.burst != 0 {
            return self.burst_one(w);
        }
        if self.wifi_len != 0 && !self.wifi_on() {
            // an older C6 image without the Wi-Fi channel: nothing can carry it (and nothing may poll the bus for it)
            self.wifi.fill(0);
            self.wifi_len = 0;
        }
        #[cfg(feature = "wifi-scan")]
        if self.scan_ask && !self.wifi_on() {
            self.scan_ask = false;
        }
        #[cfg(feature = "net")]
        if self.net_tx_len != 0 && !self.net_on() {
            self.net_tx_len = 0;
        }
        #[cfg(feature = "lora")]
        self.lora_drop_unoffered();
        #[cfg(feature = "bt")]
        self.bt_credit();
        if !self.wants_out() || !self.buffer_free(w)? {
            return Ok(());
        }
        if self.build_request(now) || self.build_carrier(now) {
            self.flush(w, now)?;
        }
        Ok(())
    }

    fn wants_out(&self) -> bool {
        self.diag_len != 0
            || self.bl_len != 0
            || self.wifi_len != 0
            || self.net_pending()
            || self.lora_wants()
            || self.scan_pending()
            || self.bt_pending()
            || self.link.needs_carrier()
    }

    #[cfg(feature = "net")]
    fn net_pending(&self) -> bool {
        self.net_tx_len != 0
    }

    #[cfg(feature = "wifi-scan")]
    fn scan_pending(&self) -> bool {
        self.scan_ask
    }

    #[cfg(not(feature = "wifi-scan"))]
    fn scan_pending(&self) -> bool {
        false
    }

    #[cfg(feature = "bt")]
    fn bt_pending(&self) -> bool {
        self.bt_wants()
    }

    #[cfg(not(feature = "bt"))]
    fn bt_pending(&self) -> bool {
        false
    }

    #[cfg(feature = "bt")]
    fn build_bt_opt(&mut self, now: u32) -> bool {
        self.build_bt(now)
    }

    #[cfg(not(feature = "bt"))]
    fn build_bt_opt(&mut self, _now: u32) -> bool {
        false
    }

    #[cfg(feature = "lora")]
    fn lora_wants(&self) -> bool {
        self.lora_pending()
    }

    #[cfg(not(feature = "lora"))]
    fn lora_wants(&self) -> bool {
        false
    }

    #[cfg(feature = "lora")]
    fn build_lora_opt(&mut self, now: u32) -> bool {
        self.build_lora(now)
    }

    #[cfg(not(feature = "lora"))]
    fn build_lora_opt(&mut self, _now: u32) -> bool {
        false
    }

    #[cfg(not(feature = "net"))]
    fn net_pending(&self) -> bool {
        false
    }

    fn build_request(&mut self, now: u32) -> bool {
        if self.diag_len != 0 && self.link.may_send(Channel::Diag) {
            let p = self.diag.get(..self.diag_len).unwrap_or(&[]);
            if let Ok(n) = self.link.send(Channel::Diag, p, &mut self.tx) {
                self.diag_len = 0;
                self.commit(n, now);
                return true;
            }
        }
        if self.bl_len != 0 && self.link.may_send(Channel::Backlight) {
            let p = self.bl.get(..self.bl_len).unwrap_or(&[]);
            if let Ok(n) = self.link.send(Channel::Backlight, p, &mut self.tx) {
                self.bl_len = 0;
                self.commit(n, now);
                return true;
            }
        }
        if self.wifi_len != 0 && self.link.may_send(Channel::Wifi) {
            let p = self.wifi.get(..self.wifi_len).unwrap_or(&[]);
            if let Ok(n) = self.link.send(Channel::Wifi, p, &mut self.tx) {
                self.wifi.fill(0);
                self.wifi_len = 0;
                self.commit(n, now);
                return true;
            }
        }
        self.build_scan(now) || self.build_net(now) || self.build_lora_opt(now) || self.build_bt_opt(now)
    }

    #[cfg(feature = "wifi-scan")]
    fn build_scan(&mut self, now: u32) -> bool {
        if self.scan_ask && self.wifi_on() && self.link.may_send(Channel::Wifi) {
            let mut b = [0u8; 1];
            if lichen_link::wifi::Request::ScanReq.encode(&mut b).is_some()
                && let Ok(n) = self.link.send(Channel::Wifi, &b, &mut self.tx)
            {
                self.scan_ask = false;
                self.commit(n, now);
                return true;
            }
        }
        false
    }

    #[cfg(not(feature = "wifi-scan"))]
    fn build_scan(&mut self, _now: u32) -> bool {
        false
    }

    #[cfg(feature = "net")]
    fn build_net(&mut self, now: u32) -> bool {
        if self.net_tx_len != 0 && self.link.may_send(Channel::Net) {
            let p = self.net_tx.get(..self.net_tx_len).unwrap_or(&[]);
            if let Ok(n) = self.link.send(Channel::Net, p, &mut self.tx) {
                self.net_tx_len = 0;
                self.stats.net_tx = self.stats.net_tx.saturating_add(1);
                self.commit(n, now);
                return true;
            }
        }
        false
    }

    #[cfg(not(feature = "net"))]
    fn build_net(&mut self, _now: u32) -> bool {
        false
    }

    fn build_carrier(&mut self, now: u32) -> bool {
        for ch in [
            Channel::Control,
            Channel::Diag,
            Channel::Backlight,
            Channel::Lora,
            Channel::Wifi,
            Channel::Net,
            #[cfg(feature = "bt")]
            Channel::Hci,
        ] {
            match self.link.carrier(ch, &mut self.tx) {
                Ok(n) => {
                    self.commit(n, now);
                    return true;
                }
                Err(SendError::Nothing | SendError::ChannelOff) => {}
                Err(_) => return false,
            }
        }
        false
    }

    /// Replay the last frame while slave buffers last; the rest of the burst waits for the ring to recover.
    fn burst_one<W: Wire>(&mut self, w: &mut W) -> Result<(), W::Err> {
        // At most BURST_PER_POLL writes a pass: a C6 that re-arms inline would otherwise keep core 0 here for seconds
        // (past the health monitor's hang limit and the device's host-loss time).
        for _ in 0..BURST_PER_POLL {
            if self.burst == 0 {
                break;
            }
            if !self.buffer_free(w)? {
                return Ok(());
            }
            let n = self.last_len;
            self.write_out(w, n)?;
            self.stats.burst_frames = self.stats.burst_frames.saturating_add(1);
            self.burst = self.burst.saturating_sub(1);
        }
        Ok(())
    }
}

/// `now` is at or past `t`, on a wrapping ms clock (within half the range).
fn time_reached(now: u32, t: u32) -> bool {
    now.wrapping_sub(t) < (1 << 31)
}

const _: () = assert!(MAX_PAYLOAD >= DIAG_MAX);
const _: () = assert!(HEADER_LEN < MAX_FRAME);
