//! The C6's end of the P4 <-> C6 link (#736): the same `lichen_link::Link` the P4 runs (as `Role::Device`), the buffer
//! pools, and the channels this end serves (control, diag, backlight, and Wi-Fi's control bodies, #770). No registers and no unsafe: the
//! kernel's SDIO glue moves buffers between the hardware and this engine and calls [`Engine::poll`] on every pass.
//!
//! Rules this file keeps:
//! - **Zero copy, one owner.** A received frame stays in its receive buffer until it is fully handled; the diag echo
//!   even stays there until the echo frame is built (its credit is returned then, not before). Every buffer is owned by
//!   exactly one of: free, the software, the DMA (`pool`).
//! - **Backpressure, never a drop.** A received frame is only handled when a transmit buffer is free for its reply; a
//!   credit is granted only after the buffer it would fill is free again, and a reply is queued per credit, so no queue
//!   here can overflow (the queue sizes equal the credits, checked at compile time).
//! - **Commit on encode.** `Link` advances its sequence numbers when it builds a frame, so a built frame always
//!   reaches the transmit queue; nothing builds a frame without a buffer to put it in.
//! - **Priority.** The next frame to build is chosen as late as possible (one frame queued behind the one on the wire),
//!   by `lichen_link::Scheduler`: control first, so bulk traffic cannot delay it by more than one frame.
use crate::fifo::Fifo;
use crate::lora::LoraPath;
use crate::rx::{Ready, RxPath};
use crate::stats::Stats;
use crate::tx::{TxPath, TxStart};
use crate::wish::Wish;
use lichen_link::wifi::{
    Request, SCAN_MAX_APS, SCAN_MAX_PAGES, SCAN_PAGE_ENTRIES, SCAN_PAGE_MAX, STATUS_LEN, ScanEntry, ScanPage,
    ScanStatus, StaState, Status,
};
use lichen_link::{
    BtState, CAP_BT, CHANNELS, Channel, Config, Control, Event, HEADER_LEN, Ident, Link, MAX_FRAME, Role, Scheduler,
    VERSION_MAJOR, VERSION_MINOR, frame::frame_len,
};

/// One frame buffer: a whole link frame, and the buffer size the P4's `essl::Link::new` is told (both ends share it).
pub const FRAME_BUF: usize = MAX_FRAME;
pub const RX_BUFS: usize = 16 + HCI_CREDIT as usize;
pub const TX_BUFS: usize = 6;
/// What this end can receive per channel before it grants more: the P4 may have this many frames outstanding.
/// Wi-Fi (#770) takes one: its bodies are copied out at once, so one buffer keeps up.
/// LoRa (#637) takes one: a TX is copied out and answered at once, and its credit returns with the TX_ACK.
pub const CREDITS: [u16; CHANNELS] = [4, 2, 2, 1, 1, HCI_CREDIT, 0, NET_Q as u16];
/// Bluetooth's packets (#873): one at a time, and none in an image without a controller.
const HCI_CREDIT: u16 = if cfg!(feature = "ble") { 1 } else { 0 };
/// Ethernet frames (#870) the P4 may have outstanding, each held in its receive buffer until the radio takes it; and frames
/// queued toward the P4 (copied: the radio thread hands them over with `put_net`).
pub const NET_Q: usize = 4;
pub const WINDOW: u16 = 4;
pub const HEARTBEAT_MS: u32 = 1000;
/// Silence from the P4 for this long (at least twice the heartbeat interval) declares it lost.
pub const LOSS_MS: u32 = 5000;
/// The queue of Ethernet frames toward the P4 is full and the P4 took none for this long: it is not reading (a P4 that was reset
/// counts as present for [`LOSS_MS`]), and frames from the air are thrown away instead of left waiting in the driver.
pub const NET_STALL_MS: u32 = 500;
/// The least time between the end of a scan and the start of the next (a scan sends probe requests on every channel). A scan
/// asked earlier waits.
pub const SCAN_PAUSE_MS: u32 = 3000;
/// esp_chip_id_t ESP_CHIP_ID_ESP32C6.
pub const CHIP_ESP32C6: u8 = 13;
/// Diag channel bodies start with one byte naming their kind (rev-736 L4; #636 left the bodies open). Host to device:
/// [`DIAG_ECHO`] then any bytes; the device answers with [`DIAG_ECHO_REPLY`] and the same bytes. Device to host:
/// [`DIAG_LINE`] then the diag line's text. Every other kind (0 and 4..=255 are reserved) is refused: counted in
/// `diag_bad_kind`, its credit returned, nothing answered.
pub const DIAG_LINE: u8 = 1;
pub const DIAG_ECHO: u8 = 2;
pub const DIAG_ECHO_REPLY: u8 = 3;
/// How many fields `Engine::diag_fields` puts (pinned by a host test; the kernel asserts at compile time that these
/// and its own extras fit the diag line's tail).
pub const DIAG_FIELDS: usize = 21;
/// The longest diag line the link carries (the diag crate's line plus the SDIO counters).
pub const LINE_MAX: usize = 1024;
/// The longest text `set_line` keeps (the kind byte is part of the frame body).
pub const TEXT_MAX: usize = LINE_MAX - 1;

const CTL_Q: usize = CREDITS[0] as usize;
const ECHO_Q: usize = CREDITS[1] as usize;
const BL_Q: usize = CREDITS[2] as usize;
// frames that can be waiting for a reply never exceed the credits that were granted for them, and the DMA list
// keeps two buffers beyond them for the P4's credit-free frames (handshake, carriers, heartbeats)
const _: () = assert!(
    CREDITS[0] + CREDITS[1] + CREDITS[2] + CREDITS[3] + CREDITS[4] + CREDITS[5] + CREDITS[7] + 2 <= RX_BUFS as u16
);
const _: () = assert!(TX_BUFS >= 4);
const _: () = assert!(FRAME_BUF.is_multiple_of(4) && FRAME_BUF <= 16383, "a descriptor takes a 14-bit size, in words");
const _: () = assert!(LOSS_MS >= 2 * HEARTBEAT_MS);

/// The frame memory. The kernel puts one in a static; the DMA writes the receive buffers it owns and reads the
/// transmit buffers it owns, the engine touches only the ones the pools say it owns.
#[repr(C, align(4))]
pub struct Bufs {
    pub rx: [[u8; FRAME_BUF]; RX_BUFS],
    pub tx: [[u8; FRAME_BUF]; TX_BUFS],
}

impl Bufs {
    pub const fn new() -> Bufs {
        Bufs { rx: [[0; FRAME_BUF]; RX_BUFS], tx: [[0; FRAME_BUF]; TX_BUFS] }
    }
}

impl Default for Bufs {
    fn default() -> Self {
        Self::new()
    }
}

/// The link configuration the device offers (the handshake intersects it with the host's). `station`: this build runs
/// the Wi-Fi station (#770), so it offers the Wi-Fi channel; the radio-less recovery kernel does not.
pub fn link_config(build_id: u32, station: bool, lora: bool) -> Config {
    let wifi = if station { Channel::Wifi.cap() | Channel::Net.cap() } else { 0 };
    let lora = if lora { Channel::Lora.cap() } else { 0 };
    let hci = if station && cfg!(feature = "ble") { Channel::Hci.cap() } else { 0 };
    Config {
        // every image answers when asked for Bluetooth, also the ones without a controller (#873)
        caps: Channel::Control.cap() | Channel::Diag.cap() | Channel::Backlight.cap() | wifi | lora | hci | CAP_BT,
        required: Channel::Control.cap(),
        max_frame: FRAME_BUF as u16,
        window: WINDOW,
        credits: CREDITS,
        build_id,
        heartbeat_ms: HEARTBEAT_MS,
        loss_ms: LOSS_MS,
    }
}

/// The two clocks one pass needs, and nothing else: time comes in, never read from a register in here.
#[derive(Clone, Copy, Debug)]
pub struct Time {
    pub ms: u32,
    pub us: u64,
}

/// The backlight hardware (display and keyboard PWM). The engine clamps and answers; this applies.
pub trait Backlight {
    /// Set both levels (percent 0..=100, as requested; `crate::backlight::held` is the rule the hardware applies).
    /// The levels in effect afterwards, read back from the hardware, or `None` when this build cannot drive the pins
    /// (the reply then says so, it never claims a level that is not there).
    fn apply(&mut self, display: u8, keyboard: u8) -> Option<(u8, u8)>;
    /// The levels in effect now.
    fn level(&self) -> (u8, u8);
}

/// No PWM driver yet: the C6 stage leaves both pins driven high, i.e. full.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoBacklight;

impl Backlight for NoBacklight {
    fn apply(&mut self, _: u8, _: u8) -> Option<(u8, u8)> {
        None
    }
    fn level(&self) -> (u8, u8) {
        (100, 100)
    }
}

/// Backlight channel payloads (this crate defines them; #636 left the bodies open). Request: `[1, display %, keyboard %]`
/// sets, `[2]` reads. Reply: `[op | 0x80, status, display %, keyboard %]` with the levels in effect after the
/// request, read back from the hardware. 0 is off, any other level is held to [`BL_MIN`]..=[`BL_MAX`] (the v2 rule,
/// `crate::backlight`); a request above 100 is bad. Status 0 applied, 1 this build cannot drive the backlight, 2 bad.
pub const BL_SET: u8 = 1;
pub const BL_GET: u8 = 2;
pub const BL_REPLY: u8 = 0x80;
pub const BL_OK: u8 = 0;
pub const BL_UNSUPPORTED: u8 = 1;
pub const BL_BAD: u8 = 2;
pub const BL_MIN: u8 = crate::backlight::MIN;
pub const BL_MAX: u8 = crate::backlight::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pending {
    Ident,
    QuiesceAck(u32),
    Time(u64),
}

/// The station is stopped, or never reported (it starts stopped).
fn station_off(s: Option<Status>) -> bool {
    s.is_none_or(|s| matches!(s.state, StaState::Off | StaState::Fault))
}

/// What a received frame asks for, copied out of the buffer so the buffer can be released.
enum Act {
    Nothing,
    /// A HELLO was accepted (the agreed frame size): the old session's queued frames and pending answers are void.
    Up(u16),
    Echo,
    /// A diag body whose kind byte is not an echo request.
    DiagRejected,
    Backlight([u8; 3], usize),
    /// A Wi-Fi body, decoded (`None`: refused).
    Wifi(Option<Request>),
    Ctl(Control),
    /// An Ethernet channel body (#870): a frame (kept in its buffer for the radio) or a refusal.
    Net(bool),
    /// A LoRa body, handled when it arrived: whether the host's credit goes back at once (#637).
    Lora(bool),
}

fn classify(ev: Event<'_>) -> Act {
    match ev {
        Event::Up(est) => Act::Up(est.max_frame),
        // a refused HELLO leaves an established session alone (link README): nothing is void
        Event::Data { channel: Channel::Diag, payload } => {
            if payload.first() == Some(&DIAG_ECHO) {
                Act::Echo
            } else {
                Act::DiagRejected
            }
        }
        Event::Data { channel: Channel::Backlight, payload } => {
            let mut b = [0u8; 3];
            let n = payload.len().min(3);
            if let (Some(d), Some(s)) = (b.get_mut(..n), payload.get(..n)) {
                d.copy_from_slice(s);
            }
            // a request longer than any defined one is bad whatever its first bytes say
            Act::Backlight(b, if payload.len() > 3 { 4 } else { n })
        }
        Event::Data { channel: Channel::Wifi, payload } => Act::Wifi(Request::decode(payload)),
        Event::Data { channel: Channel::Net, payload } => {
            Act::Net(matches!(lichen_link::net::decode(payload), Ok(lichen_link::net::NetMsg::Frame(_))))
        }
        Event::Control(c) => Act::Ctl(c),
        _ => Act::Nothing,
    }
}

/// Where a scan (#871) stands.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Scan {
    None,
    /// The host asked; the radio thread has not taken it.
    Asked,
    /// The radio thread scans, and this session waits for the result.
    Runs,
    /// The radio thread still scans, for a session that is over: nobody gets the result.
    Void,
}

/// The link device end with its pools. `B` drives the backlight.
pub struct Engine<B: Backlight> {
    link: Link,
    sched: Scheduler,
    pub rx: RxPath<RX_BUFS>,
    pub tx: TxPath<TX_BUFS>,
    pub stats: Stats,
    backlight: B,
    ctl: Fifo<Pending, CTL_Q>,
    /// Receive buffers held until their echo is built: `len` is the payload length (it starts at `HEADER_LEN`).
    echo: Fifo<Ready, ECHO_Q>,
    bl: Fifo<[u8; 4], BL_Q>,
    line: [u8; LINE_MAX],
    line_len: usize,
    line_pending: bool,
    /// The frame size the last handshake agreed (the smaller of the two ends'): a diag line is cut to fit it.
    max_frame: usize,
    fw_id: u32,
    md5: [u8; 16],
    /// Boot generation (TIME's `gen`): never 0, different on every boot.
    boot_gen: u32,
    /// The token of the last QUIESCE the host sent that has been acknowledged. The radio thread sees it in
    /// [`Engine::take_wifi`] as a LEAVE.
    pub quiesced: Option<u32>,
    /// What the host wants of the station and for how long, and whether it asked for the status; taken by the
    /// radio thread ([`Engine::take_wifi`]).
    wish: Wish,
    wifi_ask: bool,
    /// The clock as of the last `poll`.
    now_ms: u32,
    /// The station's latest status: `wifi_out` waits for the Wi-Fi credit, `wifi_last` is sent again at every link-up.
    wifi_out: Option<Status>,
    wifi_last: Option<Status>,
    /// The scan of the host (#871), and below the pages of a finished one waiting for the host.
    scan: Scan,
    /// When the last scan ended; a new session does not forget it.
    scan_ended: Option<u32>,
    scan_out: Fifo<ScanPage, SCAN_MAX_PAGES>,
    /// This build runs the station ([`Engine::with_station`]).
    station: bool,
    /// A QUIESCE whose ack waits for both radios (QUIESCE_ACK means the radios are stopped).
    quiesce_hold: Option<u32>,
    /// The Ethernet channel (#870): frames from the host waiting for the radio (their receive buffers are held), frames from the
    /// radio waiting for the host, whether the station is up, and a NOT_UP signal owed to the host.
    net_in: Fifo<Ready, NET_Q>,
    net_out: Fifo<NetSlot, NET_Q>,
    /// Since when `net_out` is full without the host taking a frame.
    net_full_ms: Option<u32>,
    net_up: bool,
    net_notup: bool,
    /// NOT_UP was sent in this down period (one signal per transition, not per frame).
    net_notup_sent: bool,
    /// The LoRa channel (#637): offered only by a build with the radio thread (`with_lora`).
    lora_on: bool,
    pub lora: LoraPath,
    /// What to tell the host about Bluetooth (#873); a newer state replaces one not yet sent.
    bt_out: Option<BtState>,
    #[cfg(feature = "ble")]
    pub ble: crate::ble::BlePath,
}

/// One Ethernet frame waiting for the host.
#[derive(Clone, Copy)]
struct NetSlot {
    len: u16,
    data: [u8; lichen_link::net::MAX_ETH],
}

impl<B: Backlight> Engine<B> {
    pub fn new(fw_id: u32, md5: [u8; 16], boot_gen: u32, backlight: B) -> Self {
        Engine {
            link: Link::new(Role::Device, link_config(fw_id, false, false)),
            sched: Scheduler::new(),
            rx: RxPath::new(),
            tx: TxPath::new(),
            stats: Stats::default(),
            backlight,
            ctl: Fifo::new(),
            echo: Fifo::new(),
            bl: Fifo::new(),
            line: [0; LINE_MAX],
            line_len: 0,
            line_pending: false,
            max_frame: FRAME_BUF,
            fw_id,
            md5,
            boot_gen: boot_gen.max(1),
            quiesced: None,
            wish: Wish::new(),
            now_ms: 0,
            wifi_ask: false,
            wifi_out: None,
            wifi_last: None,
            scan: Scan::None,
            scan_ended: None,
            scan_out: Fifo::new(),
            station: false,
            quiesce_hold: None,
            net_in: Fifo::new(),
            net_out: Fifo::new(),
            net_full_ms: None,
            net_up: false,
            net_notup: false,
            net_notup_sent: false,
            lora_on: false,
            lora: LoraPath::new(),
            bt_out: None,
            #[cfg(feature = "ble")]
            ble: crate::ble::BlePath::new(),
        }
    }

    /// This build runs the Wi-Fi station: offer the Wi-Fi channel, and hold a QUIESCE_ACK until the station is off.
    /// Before the first handshake only.
    pub fn with_station(mut self) -> Self {
        self.station = true;
        self.link = Link::new(Role::Device, link_config(self.fw_id, true, self.lora_on));
        self
    }

    /// This build runs the LoRa radio thread: offer channel 3. The radio starts `Off` and takes nothing until the thread says
    /// `Ready` (`lora.set_state`). Before the first handshake only.
    pub fn with_lora(mut self) -> Self {
        self.lora_on = true;
        self.link = Link::new(Role::Device, link_config(self.fw_id, self.station, true));
        self
    }

    pub fn link(&self) -> &Link {
        &self.link
    }

    pub fn backlight(&self) -> &B {
        &self.backlight
    }

    /// The SDIO path's counters for the diag line (directive §7): throughput and errors, pool use (low-water marks and
    /// buffers denied), queue saturation and drops. At most `lichen_c6_diag::TAIL_MAX` fields, short keys.
    pub fn diag_fields(&self, mut put: impl FnMut(&'static str, u32)) {
        put("sd_link", u32::from(self.link.state() == lichen_link::State::Up));
        self.stats.fields(&mut put);
        put("sd_rxlow", u32::from(self.rx.pool().low_water()));
        put("sd_txlow", u32::from(self.tx.pool().low_water()));
        put("sd_rxden", self.rx.pool().denied());
        put("sd_txden", self.tx.pool().denied());
        put("sd_ovf", self.rx.oversize);
    }

    /// The latest diag line to send on the diag channel; a line not yet sent is replaced (and counted).
    pub fn set_line(&mut self, text: &[u8]) {
        let n = text.len().min(TEXT_MAX);
        if n < text.len() {
            Stats::bump(&mut self.stats.line_truncated);
        }
        // with no host (link down) nothing could have sent the old line: replacing it is not a drop
        if self.line_pending && self.link.state() == lichen_link::State::Up {
            Stats::bump(&mut self.stats.line_overwritten);
        }
        if let Some(k) = self.line.first_mut() {
            *k = DIAG_LINE;
        }
        if let (Some(d), Some(s)) = (self.line.get_mut(1..n.saturating_add(1)), text.get(..n)) {
            d.copy_from_slice(s);
        }
        self.line_len = n.saturating_add(1);
        self.line_pending = true;
    }

    /// Test hook: a diag line that cannot be built (an empty body is refused by the link), pending.
    #[cfg(test)]
    pub(crate) fn force_unbuildable_line(&mut self) {
        self.line_len = 0;
        self.line_pending = true;
    }

    /// The station's next request: the host's wanted network (JOIN or LEAVE) first, then a status request. A QUIESCE
    /// (install or reset: the radios must be off) reads as LEAVE, ahead of anything the host asked before it.
    pub fn take_wifi(&mut self) -> Option<Request> {
        if let Some(w) = self.wish.take() {
            return Some(w);
        }
        core::mem::take(&mut self.wifi_ask).then_some(Request::StatusReq)
    }

    /// The station's status changed: send it (a newer one replaces one not yet sent).
    pub fn set_wifi_status(&mut self, s: Status) {
        self.wifi_out = Some(s);
        self.wifi_last = Some(s);
    }

    /// The receive buffer the DMA completes next, for the glue to look at its descriptor.
    pub fn rx_head(&self) -> Option<u8> {
        self.rx.head()
    }

    /// A receive completion from the DMA (the head armed buffer is done): `len` bytes, `eof` when the packet ended.
    pub fn rx_done(&mut self, len: u16, eof: bool) {
        if self.rx.complete(len, eof).is_err() {
            Stats::bump(&mut self.stats.rx_spurious);
        }
    }

    /// The next frame for the DMA, if it is idle.
    pub fn tx_next(&mut self) -> Option<TxStart> {
        self.tx.start()
    }

    /// The host read the frame in flight.
    pub fn tx_done(&mut self) {
        if self.tx.finish().is_none() {
            Stats::bump(&mut self.stats.tx_spurious);
        }
    }

    /// A receive buffer to hand to the DMA now, if one is free.
    pub fn rx_arm(&mut self) -> Option<u8> {
        self.rx.arm()
    }

    /// The host asked for a counter resync (or the hardware was reset): every buffer is free, every queue empty, the
    /// session is void and the counters start again at 0. The caller resets the hardware first.
    pub fn resync(&mut self) {
        self.rx.reset();
        self.tx.reset();
        self.end_session();
        self.link.link_lost();
        Stats::bump(&mut self.stats.resyncs);
    }

    /// All the work that needs no register: handle received frames, run the link timers, build the next frame.
    /// `entropy` is a fresh 32-bit value for the session nonce.
    pub fn poll(&mut self, bufs: &mut Bufs, t: Time, entropy: u32) {
        self.now_ms = t.ms;
        self.link.set_nonce(entropy);
        self.lora.tick(t.us / 1000);
        while self.handle_one(bufs) {}
        self.timers(bufs, t);
        #[cfg(feature = "ble")]
        self.bt_tell();
        self.ack_quiesce();
        self.build_one(bufs, t);
    }

    /// The session is over and its host may be back at once: LoRa is off now, the station when nobody asks in time ([`Wish`]).
    fn end_session(&mut self) {
        self.drop_work();
        self.wish.session_over(self.now_ms);
        // a scan is no reason to keep the radio on for a session that is over
        if self.scan == Scan::Void && !self.wish.joined() {
            self.wish.leave();
        }
    }

    /// Everything waiting for a peer that is gone or a session that is void.
    fn drop_work(&mut self) {
        self.ctl.clear();
        self.quiesce_hold = None;
        self.bl.clear();
        while let Some(h) = self.echo.pop() {
            let _ = self.rx.release(h.buf);
        }
        while let Some(h) = self.net_in.pop() {
            let _ = self.rx.release(h.buf);
        }
        self.net_out.clear();
        self.net_full_ms = None;
        self.net_notup = false;
        self.net_notup_sent = false;
        self.lora.session_reset();
        self.bt_out = None;
        #[cfg(feature = "ble")]
        self.ble.session_reset();
        self.scan = match self.scan {
            Scan::Runs | Scan::Void => Scan::Void,
            Scan::None | Scan::Asked => Scan::None,
        };
        self.scan_out.clear();
        self.tx.drop_queued();
    }

    fn timers(&mut self, bufs: &mut Bufs, t: Time) {
        self.wish.tick(t.ms);
        let mut scratch = [0u8; HEADER_LEN];
        if let Ok(Some(rx)) = self.link.tick(t.ms, &mut scratch) {
            if rx.event == Event::PeerLost {
                Stats::bump(&mut self.stats.peer_lost);
                self.drop_work();
                // the radio transmits only while a host wants it: a host that went silent wants nothing until it says so
                if self.station {
                    self.wish.leave();
                }
            } else if self.tx.queued() == 0 {
                self.queue_scratch(bufs, &scratch, rx.reply);
            }
            // else a frame is already queued behind the one on the wire and carries the ack itself (rev-736 L2)
        }
    }

    /// A heartbeat built into a stack buffer goes into a transmit buffer; with none free it is lost, which costs the
    /// P4 nothing (a heartbeat has no sequence number or credit; the next one follows).
    fn queue_scratch(&mut self, bufs: &mut Bufs, scratch: &[u8], n: usize) {
        let frame = scratch.get(..n);
        let slot = self.tx.alloc().and_then(|j| bufs.tx.get_mut(usize::from(j)).map(|b| (j, b)));
        match (slot, frame) {
            (Some((j, b)), Some(f)) => {
                if let Some(d) = b.get_mut(..n) {
                    d.copy_from_slice(f);
                }
                self.finish_tx(j, n);
            }
            (Some((j, _)), None) => {
                let _ = self.tx.discard(j);
            }
            (None, _) => Stats::bump(&mut self.stats.hb_dropped),
        }
    }

    fn finish_tx(&mut self, j: u8, n: usize) {
        Stats::bump(&mut self.stats.tx_frames);
        Stats::add(&mut self.stats.tx_bytes, n);
        if self.tx.queue(j, n as u16).is_err() {
            // cannot happen (one frame is queued at a time); keep the books right if it does
            let _ = self.tx.discard(j);
            self.link.link_lost();
            self.end_session();
        }
    }

    /// One received frame, if there is a transmit buffer for its reply. False when none was handled.
    fn handle_one(&mut self, bufs: &mut Bufs) -> bool {
        let Some(r) = self.rx.peek_ready() else { return false };
        let Some(j) = self.tx.alloc() else {
            Stats::bump(&mut self.stats.tx_stall);
            return false;
        };
        self.rx.pop_ready();
        let Bufs { rx, tx } = bufs;
        let (rb, tb) = (rx.get(usize::from(r.buf)), tx.get_mut(usize::from(j)));
        let (Some(rb), Some(tb)) = (rb, tb) else {
            let _ = self.tx.discard(j);
            let _ = self.rx.release(r.buf);
            Stats::bump(&mut self.stats.rx_bad);
            return true;
        };
        let got = rb.get(..usize::from(r.len).min(FRAME_BUF)).unwrap_or(&[]);
        // the transport pads to words: the frame is what its own header says (lichen_link::frame_len)
        let frame = match frame_len(got) {
            Ok(n) => got.get(..n),
            Err(lichen_link::Refusal::Short) => None,
            Err(_) => {
                Stats::bump(&mut self.stats.rx_bad);
                None
            }
        };
        let Some(frame) = frame else {
            // fewer bytes than the header (or the header's own length) says: one cause, one counter
            if got.len() < HEADER_LEN || frame_len(got).is_ok() {
                Stats::bump(&mut self.stats.rx_short);
            }
            let _ = self.tx.discard(j);
            let _ = self.rx.release(r.buf);
            return true;
        };
        Stats::bump(&mut self.stats.rx_frames);
        Stats::add(&mut self.stats.rx_bytes, frame.len());
        let (act, reply) = match self.link.on_frame(frame, tb) {
            Ok(rx) => match rx.event {
                // the body is copied out here, in its receive buffer's lifetime: the policy answers it
                Event::Data { channel: Channel::Lora, payload } if self.lora_on => {
                    (Act::Lora(self.lora.from_host(payload)), rx.reply)
                }
                #[cfg(feature = "ble")]
                Event::Data { channel: Channel::Hci, payload } => {
                    self.ble.from_host(payload);
                    (Act::Nothing, rx.reply)
                }
                ev => (classify(ev), rx.reply),
            },
            Err(_) => (Act::Nothing, 0),
        };
        let payload_len = frame.len().saturating_sub(HEADER_LEN);
        self.act(act, r.buf, payload_len);
        if reply > 0 {
            self.finish_tx(j, reply);
        } else {
            let _ = self.tx.discard(j);
        }
        true
    }

    /// Carry out what a frame asked for; the receive buffer `buf` is released here unless the echo keeps it.
    fn act(&mut self, act: Act, buf: u8, payload_len: usize) {
        let mut keep = false;
        let mut grant = None;
        match act {
            Act::Nothing => {}
            Act::Up(max_frame) => {
                // the reply is queued after this: frames built for the old session must not go out first
                self.end_session();
                self.max_frame = usize::from(max_frame);
                // a new host session has not seen the station: tell it again
                self.wifi_out = self.wifi_last;
                Stats::bump(&mut self.stats.up);
            }
            Act::Echo => {
                Stats::bump(&mut self.stats.echo);
                keep = self.echo.push(Ready { buf, len: payload_len as u16 }).is_ok();
            }
            Act::DiagRejected => {
                Stats::bump(&mut self.stats.diag_bad_kind);
                grant = Some(Channel::Diag);
            }
            Act::Backlight(b, n) => {
                let reply = self.backlight_request(b, n);
                if self.bl.push(reply).is_err() {
                    // unreachable (the queue holds one reply per credit); answer nothing rather than overflow
                    Stats::bump(&mut self.stats.backlight_bad);
                }
            }
            Act::Wifi(r) => {
                self.wifi_request(r);
                grant = Some(Channel::Wifi);
            }
            Act::Net(frame) => grant = self.net_from_host(frame, buf, payload_len, &mut keep),
            Act::Lora(true) => grant = Some(Channel::Lora),
            Act::Lora(false) => {}
            Act::Ctl(c) => grant = self.control(c),
        }
        if !keep {
            let _ = self.rx.release(buf);
        }
        if let Some(g) = grant {
            let _ = self.link.grant(g, 1);
        }
    }

    /// A frame from the host: kept in its receive buffer for the radio when the station is up and there is room; dropped
    /// (credit back at once) when not, with one NOT_UP signal owed per down period. The credit of a kept frame returns when
    /// the radio has taken it (`net_pop`).
    fn net_from_host(&mut self, frame: bool, buf: u8, payload_len: usize, keep: &mut bool) -> Option<Channel> {
        if !frame {
            Stats::bump(&mut self.stats.net_bad);
            return Some(Channel::Net);
        }
        if !self.net_up {
            Stats::bump(&mut self.stats.net_drop_down);
            self.net_notup = !self.net_notup_sent;
            return Some(Channel::Net);
        }
        if self.net_in.push(Ready { buf, len: payload_len as u16 }).is_ok() {
            Stats::bump(&mut self.stats.net_rx);
            *keep = true;
            None
        } else {
            Stats::bump(&mut self.stats.net_drop_full);
            Some(Channel::Net)
        }
    }

    /// The radio side: whether the station is associated. Going down empties the queues; a frame the host sends while it is
    /// down is dropped with one NOT_UP signal.
    pub fn set_net_up(&mut self, up: bool) {
        if up == self.net_up {
            return;
        }
        self.net_up = up;
        self.net_notup_sent = false;
        if !up {
            while let Some(h) = self.net_in.pop() {
                let _ = self.rx.release(h.buf);
                let _ = self.link.grant(Channel::Net, 1);
            }
            self.net_out.clear();
            self.net_full_ms = None;
        }
        self.net_notup = false;
    }

    /// The next Ethernet frame from the host for the radio, borrowed from its receive buffer; `net_pop` releases it.
    pub fn net_front<'a>(&self, bufs: &'a Bufs) -> Option<&'a [u8]> {
        let r = self.net_in.peek()?;
        let b = bufs.rx.get(usize::from(r.buf))?;
        let at = HEADER_LEN;
        b.get(at..at.checked_add(usize::from(r.len))?)
    }

    /// The radio took the frame `net_front` showed: its buffer and the host's credit go back.
    pub fn net_pop(&mut self) {
        if let Some(r) = self.net_in.pop() {
            let _ = self.rx.release(r.buf);
            let _ = self.link.grant(Channel::Net, 1);
        }
    }

    /// Whether the radio side takes the next frame from the air and hands it to `put_net`. While the host reads, only when there
    /// is a slot: a burst waits in the driver (TCP retransmits what the driver itself drops) instead of being tail-dropped here
    /// (#770). Without a host that reads, always, for `put_net` to throw away: nobody will ever want those frames (a new host
    /// starts with a new lease), and each one left in the driver holds 1,850 B of the radio heap, 44 KB for the 24 that may wait.
    pub fn net_room(&self) -> bool {
        let stalled = self.net_full_ms.is_some_and(|at| self.now_ms.wrapping_sub(at) >= NET_STALL_MS);
        !self.net_out.is_full() || stalled
    }

    /// The radio side: a frame received on the station, to go to the host. False: dropped (the station is down, there is no
    /// session, the frame has a bad length, or the queue is full: tail drop).
    pub fn put_net(&mut self, frame: &[u8]) -> bool {
        if !self.net_up || self.link.state() != lichen_link::State::Up {
            Stats::bump(&mut self.stats.net_drop_down);
            return false;
        }
        if lichen_link::net::check_frame(frame).is_err() {
            Stats::bump(&mut self.stats.net_bad);
            return false;
        }
        // built in the queue's own slot: a NetSlot is 1.5 KiB and the SDIO thread's stack is 4 KiB (#897)
        static BLANK: NetSlot = NetSlot { len: 0, data: [0; lichen_link::net::MAX_ETH] };
        let ok = self.net_out.push_with(&BLANK, |slot| {
            slot.len = frame.len() as u16;
            if let Some(d) = slot.data.get_mut(..frame.len()) {
                d.copy_from_slice(frame);
            }
        });
        if ok && self.net_out.is_full() {
            self.net_full_ms = Some(self.now_ms);
        }
        if !ok {
            // a group-addressed frame (I/G bit of the destination) is LAN chatter the P4 mostly ignores: counted apart, so
            // `drop_full` stays the unicast loss a bench can demand to be 0
            if frame.first().is_some_and(|b| b & 1 != 0) {
                Stats::bump(&mut self.stats.net_drop_grp);
            } else {
                Stats::bump(&mut self.stats.net_drop_full);
            }
        }
        ok
    }

    /// A Wi-Fi body from the host, copied out (its buffer and credit go back at once).
    fn wifi_request(&mut self, r: Option<Request>) {
        match r {
            Some(Request::StatusReq) => self.wifi_ask = true,
            Some(Request::ScanReq) => self.scan_request(),
            Some(Request::Leave) => self.wish.leave(),
            Some(join @ Request::Join(_)) => self.wish.join(join),
            None => {
                Stats::bump(&mut self.stats.wifi_bad);
                return;
            }
        }
        Stats::bump(&mut self.stats.wifi_reqs);
    }

    /// A scan request (#871), for the radio thread; `Busy` while a join is in progress. One scan at a time: a request while one
    /// waits for its pause or runs is answered by that one's result.
    fn scan_request(&mut self) {
        let joining = self.wifi_last.is_some_and(|s| s.state == StaState::Joining);
        self.scan = match self.scan {
            Scan::Asked => Scan::Asked,
            Scan::Runs | Scan::Void => Scan::Runs,
            Scan::None if joining || !self.scan_out.is_empty() => {
                let _ = self.scan_out.push(ScanPage::refused(ScanStatus::Busy));
                Scan::None
            }
            Scan::None => Scan::Asked,
        };
    }

    /// The radio thread, in a join or a scan: a LEAVE waits, so what it is doing is to end now ([`crate::attempt::stop`]).
    pub fn leave_waits(&self) -> bool {
        self.wish.leave_waits()
    }

    /// The radio thread: a scan was asked for (once per request) and the last one is long enough ago.
    pub fn take_scan(&mut self) -> bool {
        let rested = self.scan_ended.is_none_or(|at| self.now_ms.wrapping_sub(at) >= SCAN_PAUSE_MS);
        let start = rested && self.scan == Scan::Asked;
        if start {
            self.scan = Scan::Runs;
        }
        start
    }

    /// The scan is over; whether anybody waits for its result.
    fn scan_over(&mut self) -> bool {
        self.scan_ended = Some(self.now_ms);
        core::mem::replace(&mut self.scan, Scan::None) == Scan::Runs
    }

    /// The radio thread: the scan's networks, strongest first and at most `SCAN_MAX_APS` of them, paged for the host.
    pub fn put_scan(&mut self, found: &[ScanEntry]) {
        if !self.scan_over() {
            return;
        }
        let found = found.get(..found.len().min(SCAN_MAX_APS)).unwrap_or(&[]);
        let pages = found.len().div_ceil(SCAN_PAGE_ENTRIES).max(1);
        for (i, chunk) in (0..pages).zip(found.chunks(SCAN_PAGE_ENTRIES).chain(core::iter::repeat(&[][..]))) {
            if let Some(p) = ScanPage::new(i as u8, pages as u8, chunk) {
                let _ = self.scan_out.push(p);
            }
        }
    }

    /// The radio thread: the scan could not run, or was given up.
    pub fn put_scan_fault(&mut self) {
        if self.scan_over() {
            let _ = self.scan_out.push(ScanPage::refused(ScanStatus::Fault));
        }
    }

    /// A control message from the host: queue the answer (its credit is returned when the answer is built), or
    /// return the credit at once for a message that needs none.
    fn control(&mut self, c: Control) -> Option<Channel> {
        let p = match c {
            Control::IdentReq => Pending::Ident,
            Control::Quiesce { token, .. } => {
                Stats::bump(&mut self.stats.quiesce);
                self.stop_radios();
                // the ack (and the credit with it) waits for the radios: `ack_quiesce`. A QUIESCE already waiting is
                // superseded: its credit goes back now (review-770 M1), the host gets the ack of the newest token only
                if self.quiesce_hold.replace(token).is_some() {
                    Stats::bump(&mut self.stats.ctl_dropped);
                    let _ = self.link.grant(Channel::Control, 1);
                }
                return None;
            }
            Control::TimeReq { t1 } => Pending::Time(t1),
            Control::BtSet { on } => {
                self.bt_set(on);
                return Some(Channel::Control);
            }
            // the host's ERROR and anything else that parsed: nothing to answer
            _ => return Some(Channel::Control),
        };
        if self.ctl.push(p).is_err() {
            // unreachable (the queue holds one entry per control credit)
            Stats::bump(&mut self.stats.ctl_dropped);
            return Some(Channel::Control);
        }
        None
    }

    /// What the host wants of Bluetooth (#873): there is none in this image.
    #[cfg(not(feature = "ble"))]
    fn bt_set(&mut self, on: bool) {
        self.bt_out =
            Some(if on { BtState::Refused(lichen_link::msg::bt_refusal::NOT_IN_IMAGE) } else { BtState::Off });
    }

    #[cfg(feature = "ble")]
    fn bt_set(&mut self, on: bool) {
        self.bt_out = None;
        self.ble.set(on);
    }

    /// What the controller became since the last pass, and the host's credit when its packet is dealt with.
    #[cfg(feature = "ble")]
    fn bt_tell(&mut self) {
        if let Some(s) = self.ble.take_report() {
            self.bt_out = Some(s);
        }
        if self.ble.take_credit() {
            let _ = self.link.grant(Channel::Hci, 1);
        }
    }

    /// A QUIESCE: every radio is to stop, and nothing asked before it starts one again.
    fn stop_radios(&mut self) {
        if self.station {
            self.wish.leave();
        }
        if self.scan == Scan::Asked {
            self.scan = Scan::None;
            let _ = self.scan_out.push(ScanPage::refused(ScanStatus::Busy));
        }
        self.lora.switch_off();
        #[cfg(feature = "ble")]
        self.ble.switch_off();
    }

    /// Both radio threads have stopped: the station's has taken the LEAVE, is in no scan and no join, and reports
    /// itself off, LoRa's is not ready and holds no frame.
    fn radios_off(&self) -> bool {
        let scans = matches!(self.scan, Scan::Runs | Scan::Void);
        let wifi = !self.station || (!self.wish.waits() && !scans && station_off(self.wifi_last));
        #[cfg(feature = "ble")]
        let wifi = wifi && self.ble.is_quiet();
        wifi && self.lora.is_quiet()
    }

    /// The answer to a QUIESCE, once it is true.
    fn ack_quiesce(&mut self) {
        if self.quiesce_hold.is_none() || !self.radios_off() {
            return;
        }
        if let Some(token) = self.quiesce_hold.take()
            && self.ctl.push(Pending::QuiesceAck(token)).is_err()
        {
            // unreachable: the held QUIESCE kept its control credit, so its queue slot is free
            Stats::bump(&mut self.stats.ctl_dropped);
            let _ = self.link.grant(Channel::Control, 1);
        }
    }

    /// `[op | 0x80, status, display, keyboard]` for a request of `n` bytes in `b` (4 means "longer than any request").
    fn backlight_request(&mut self, b: [u8; 3], n: usize) -> [u8; 4] {
        Stats::bump(&mut self.stats.backlight_reqs);
        let [op, a, c] = b;
        let (status, (d, k)) = match (op, n) {
            (BL_SET, 3) if a > 100 || c > 100 => {
                Stats::bump(&mut self.stats.backlight_bad);
                (BL_BAD, self.backlight.level())
            }
            (BL_SET, 3) => match self.backlight.apply(a, c) {
                Some(applied) => (BL_OK, applied),
                None => {
                    Stats::bump(&mut self.stats.backlight_unapplied);
                    (BL_UNSUPPORTED, self.backlight.level())
                }
            },
            (BL_GET, 1) => (BL_OK, self.backlight.level()),
            _ => {
                Stats::bump(&mut self.stats.backlight_bad);
                (BL_BAD, self.backlight.level())
            }
        };
        [op | BL_REPLY, status, d, k]
    }

    /// Build the next frame, when none is waiting behind the one on the wire.
    fn build_one(&mut self, bufs: &mut Bufs, t: Time) {
        if self.tx.queued() > 0 {
            return;
        }
        let mut ready = 0u32;
        if !self.ctl.is_empty() || self.bt_out.is_some() {
            ready |= Channel::Control.cap();
        }
        if !self.bl.is_empty() {
            ready |= Channel::Backlight.cap();
        }
        if !self.echo.is_empty() || self.line_pending {
            ready |= Channel::Diag.cap();
        }
        if self.wifi_out.is_some() || !self.scan_out.is_empty() {
            ready |= Channel::Wifi.cap();
        }
        if self.net_notup || !self.net_out.is_empty() {
            ready |= Channel::Net.cap();
        }
        #[cfg(feature = "ble")]
        if self.ble.has_output() {
            ready |= Channel::Hci.cap();
        }
        if self.lora.has_output() {
            ready |= Channel::Lora.cap();
        }
        let pick = if ready == 0 { None } else { self.sched.pick(&self.link, ready) };
        // nothing to say and no ack or grant owed: take no buffer (pool use stays a measure of real traffic)
        if pick.is_none() && !self.link.needs_carrier() {
            return;
        }
        let Some(j) = self.tx.alloc() else { return };
        let Some(out) = bufs.tx.get_mut(usize::from(j)) else {
            let _ = self.tx.discard(j);
            return;
        };
        // a picked channel whose frame cannot be built (rev-736 M1) must not starve the carrier that returns acks and grants
        let built = pick.and_then(|ch| self.build_on(ch, &mut bufs.rx, out, t)).or_else(|| self.build_carrier(out));
        match built {
            Some(n) => self.finish_tx(j, n),
            None => {
                let _ = self.tx.discard(j);
            }
        }
    }

    /// An empty frame that carries the ack and any credit grants, when there is something to tell the host.
    fn build_carrier(&mut self, out: &mut [u8]) -> Option<usize> {
        if !self.link.needs_carrier() {
            return None;
        }
        [
            Channel::Control,
            Channel::Diag,
            Channel::Backlight,
            Channel::Lora,
            #[cfg(feature = "ble")]
            Channel::Hci,
            Channel::Wifi,
            Channel::Net,
        ]
        .into_iter()
        .find_map(|c| self.link.carrier(c, out).ok())
    }

    fn build_on(&mut self, ch: Channel, rx: &mut [[u8; FRAME_BUF]; RX_BUFS], out: &mut [u8], t: Time) -> Option<usize> {
        match ch {
            Channel::Control => self.build_control(out, t),
            Channel::Backlight => {
                let reply = self.bl.peek()?;
                let n = self.link.send(Channel::Backlight, &reply, out).ok()?;
                self.bl.pop();
                let _ = self.link.grant(Channel::Backlight, 1);
                Some(n)
            }
            Channel::Diag => self.build_diag(rx, out),
            Channel::Wifi if self.wifi_out.is_none() => {
                let mut body = [0u8; SCAN_PAGE_MAX];
                let len = self.scan_out.peek()?.encode(&mut body)?;
                let n = self.link.send(Channel::Wifi, body.get(..len)?, out).ok()?;
                self.scan_out.pop();
                Some(n)
            }
            Channel::Wifi => {
                let mut body = [0u8; STATUS_LEN];
                let len = self.wifi_out?.encode(&mut body)?;
                let n = self.link.send(Channel::Wifi, body.get(..len)?, out).ok()?;
                self.wifi_out = None;
                Some(n)
            }
            Channel::Net => {
                if self.net_notup {
                    let n = self.link.send(Channel::Net, &lichen_link::net::NOT_UP, out).ok()?;
                    self.net_notup = false;
                    self.net_notup_sent = true;
                    Stats::bump(&mut self.stats.net_notup);
                    return Some(n);
                }
                let slot = self.net_out.peek_ref()?;
                let n = self.link.send(Channel::Net, slot.data.get(..usize::from(slot.len))?, out).ok()?;
                self.net_out.pop();
                self.net_full_ms = None;
                Stats::bump(&mut self.stats.net_tx);
                Some(n)
            }
            Channel::Lora => {
                let mut body = [0u8; lichen_link::lora::BODY_MAX];
                let (pick, len) = self.lora.peek(&mut body)?;
                let n = self.link.send(Channel::Lora, body.get(..len)?, out).ok()?;
                if self.lora.sent(pick) {
                    // the TX is answered: only now may the host send the next
                    let _ = self.link.grant(Channel::Lora, 1);
                }
                Some(n)
            }
            #[cfg(feature = "ble")]
            Channel::Hci => {
                let n = self.link.send(Channel::Hci, self.ble.peek()?, out).ok()?;
                self.ble.sent();
                Some(n)
            }
            _ => None,
        }
    }

    fn build_control(&mut self, out: &mut [u8], t: Time) -> Option<usize> {
        let Some(p) = self.ctl.peek() else {
            let n = self.link.send_control(&Control::BtState(self.bt_out?), out).ok()?;
            self.bt_out = None;
            return Some(n);
        };
        let msg = match p {
            Pending::Ident => Control::Ident(Ident {
                chip: CHIP_ESP32C6,
                major: VERSION_MAJOR,
                minor: VERSION_MINOR,
                build_id: self.fw_id,
                md5: self.md5,
                // no heap exists on the C6 yet: the fields say so rather than inventing a number
                free_heap: 0,
                min_heap: 0,
            }),
            Pending::QuiesceAck(token) => Control::QuiesceAck { token },
            Pending::Time(t1) => Control::Time { t1, t2: t.us, r#gen: self.boot_gen },
        };
        let built = self.link.send_control(&msg, out);
        match built {
            Ok(n) => {
                if let Pending::QuiesceAck(token) = p {
                    self.quiesced = Some(token);
                }
                self.ctl.pop();
                let _ = self.link.grant(Channel::Control, 1);
                Some(n)
            }
            // the peer's minor cannot take it (a minor-1 host never asked for TIME): drop it, return the credit
            Err(lichen_link::SendError::NotAllowed) => {
                Stats::bump(&mut self.stats.ctl_dropped);
                self.ctl.pop();
                let _ = self.link.grant(Channel::Control, 1);
                None
            }
            Err(_) => None,
        }
    }

    fn build_diag(&mut self, rx: &mut [[u8; FRAME_BUF]; RX_BUFS], out: &mut [u8]) -> Option<usize> {
        if let Some(h) = self.echo.peek() {
            let from = rx.get_mut(usize::from(h.buf))?;
            // the buffer is the software's until the echo is built: the reply is the request with its kind changed
            *from.get_mut(HEADER_LEN)? = DIAG_ECHO_REPLY;
            let payload = from.get(HEADER_LEN..HEADER_LEN.checked_add(usize::from(h.len))?)?;
            let n = self.link.send(Channel::Diag, payload, out).ok()?;
            self.echo.pop();
            // the echo is out: its receive buffer is free again, and only now is the credit given back
            let _ = self.rx.release(h.buf);
            let _ = self.link.grant(Channel::Diag, 1);
            return Some(n);
        }
        // cut to the agreed frame size: a line the peer cannot take whole is sent short, never kept for ever (rev-736 M1)
        let room = self.max_frame.saturating_sub(HEADER_LEN);
        if self.line_len > room {
            Stats::bump(&mut self.stats.line_truncated);
            self.line_len = room;
        }
        let sent = self.link.send(Channel::Diag, self.line.get(..self.line_len)?, out);
        if !matches!(sent, Err(lichen_link::SendError::WouldBlock(_))) {
            self.line_pending = false;
        }
        let n = sent.ok()?;
        Some(n)
    }
}
