//! The kernel's side of the radio service (#637, `svc::lora`), as cold code: the service state (`lichen_kcore::lorasvc`) for
//! the apps, and the glue that moves frames between it and the C6 link session's LoRa channel (channel 3).
//!
//! - **The radio is the C6's.** The C6 enforces the airtime policy (region cap, class 0's share, bulk off) and whether the radio
//!   is on at all; a P4 that asks is refused by name. This glue is a courier: it sends class 0 only (the session has no way to
//!   name another), takes a frame from the service only when the link is up and the C6 agreed to the channel, and sends it
//!   as it came: no payload or key is ever logged (ids, lengths and state changes only).
//! - **Who:** any app holding `cap::LORA` may send and one holding `cap::LORA_CONFIG` may choose the preset (the service checks the connection's attested caps); listening and the meter
//!   need none. The service state is not an app's: it lives in one kernel PSRAM block.
//! - **Memory:** `LoraSvc` (about 12 KB: a receive ring, four assemblies, the transmit queue, the status table and the airtime accounts) and the
//!   session's two frame slots (0.5 KB) in one kernel PSRAM block taken at the first pass with the channel agreed (or the first
//!   call), never in SRAM. An all-zero block is a fresh service and empty slots (a kcore test pins the first).
//! - **Radio mode:** receive while an app holds the service and the owner's switches allow LoRa (#952), else off; there is no transmit mode.
//!   The C6 starts every session off, so the mode is asserted at link-up, when it changes and every `METER_MS` (the answer is
//!   the meter's status).
//! - **Radio parameters (#936):** an app's `SET_PARAMS` waits in the service; this glue checks it against the band plan again
//!   (the C6 does it in earnest) and sends it as a PARAMS body when the link is up and the C6 has said it knows them. A preset the
//!   C6 took is saved (`kernel.lora.preset` in the settings log, from the serve pass, never from inside the session's event
//!   dispatch, and at a bounded rate) and sent again at every link-up before the radio listens (every C6 session starts at the default): the
//!   sequencing is `lichen_kcore::lorasvc`'s (host-tested), this glue loads, sends and saves. A saved preset the C6 now
//!   refuses leaves the default in force and is logged. The mesh default is stored as nothing.
//! - **Band sweep (#954):** an app's `SWEEP` waits in the service, which holds the rules it can check; this glue names the
//!   carriers (the whole band plan, so every app reads the same measurement) and sends it when no frame waits, only to a C6
//!   that has said it knows sweeps. The C6 decides, measures and answers; the result lives in the service's PSRAM block.
//! - **Pace:** one frame each way per serve pass. The link is polled at
//!   full speed for `HOT_MS` after a frame moved (like the Ethernet channel).
use crate::c6::cold::radios;
use crate::kprintln;
use crate::timebase::now_us;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::Relaxed};
use lichen_abi::svc::id;
use lichen_abi::svc::lora as abi;
use lichen_abi::svc::system::{Radio, RadioState};
use lichen_kcore::ipc::{ConnInfo, Moved, Services, SvcOut, MSG_MAX};
use lichen_kcore::lorasvc::{LoraSvc, Measured};
use lichen_kcore::palloc::{Error, Kind, Life, Purpose, CACHED_BASE};
use lichen_link::lora as link;
use lichen_link_host::{HostEvent, Session, Slots};

/// How long the link keeps being polled at full speed after a frame moved.
const HOT_MS: u32 = 50;
/// How often the mode is asserted again while the link is up; the C6 answers with the meter (and sends it after every frame).
const METER_MS: u32 = 30_000;
static HOT_UNTIL: AtomicU32 = AtomicU32::new(0);
static LAST_METER: AtomicU32 = AtomicU32::new(0);
/// The link came up since the mode was last asserted: assert at once.
static ASK: AtomicBool = AtomicBool::new(false);
/// The mode last sent (1 receive).
static SENT_RX: AtomicBool = AtomicBool::new(false);
static WAS_UP: AtomicBool = AtomicBool::new(false);
/// The PSRAM block's cached address, 0 until taken.
static PTR: AtomicUsize = AtomicUsize::new(0);
/// The last radio state logged (0 off, 1 ready, 2 fault, 0xFF none yet): a change is one line.
static LOGGED: AtomicU32 = AtomicU32::new(0xFF);

/// The settings key the preset the C6 took is kept under (kernel-owned: no app reads or writes it).
const PRESET_KEY: &str = "kernel.lora.preset";
/// What the kernel's one PSRAM block holds.
#[repr(C)]
struct Block {
    svc: LoraSvc,
    slots: Slots,
}

/// The block, taking it on the first call. None: PSRAM is not ready, or has no room (the caller sees EAGAIN).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn block() -> Option<*mut Block> {
    let mut p = PTR.load(Relaxed);
    if p == 0 {
        let size = core::mem::size_of::<Block>();
        match crate::psram::alloc_kernel(Kind::Data, size, Purpose::KernelData, Life::Service) {
            Ok((_, b)) => {
                p = CACHED_BASE + b.off;
                PTR.store(p, Relaxed);
                kprintln!("lora: service state in PSRAM, {size} bytes");
            }
            Err(Error::Dirty | Error::NotReady) => return None,
            Err(_) => {
                kprintln!("lora: no PSRAM block, the radio service stays unavailable");
                return None;
            }
        }
    }
    Some(p as *mut Block)
}

/// The service in the block.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn svc() -> Option<&'static mut LoraSvc> {
    // SAFETY: the block is at least `size_of::<Block>()` bytes, zeroed by the allocator and held by nothing else; an all-zero
    // `LoraSvc` is a fresh one (kcore lorasvc test `an_all_zero_service_is_a_fresh_one`; no field has an invalid zero
    // pattern), and core 0's serve loop alone calls in here (one reference at a time). The service and the slots are
    // disjoint fields: the session's `&'static mut Slots` never aliases this one.
    let svc = block().map(|b| unsafe { &mut *core::ptr::addr_of_mut!((*b).svc) })?;
    // every way in passes here: the switch holds before the service is asked anything
    svc.set_off(!radios::get().lora());
    // the accounts' hour moves whether the link is up or not (#974)
    svc.set_clock((now_us() / 1000) as u32);
    Some(svc)
}

/// Before the session is polled: a frame still waiting there does not leave a radio that was switched off (#952).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn before_poll(s: &mut Session) {
    if !radios::get().lora() {
        s.lora_drop_tx();
    }
}

/// RADIO_STATUS (#952). Takes no block: without one the link never offered the channel.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn status() -> Radio {
    let (lora, freq_khz) = match PTR.load(Relaxed) {
        0 => (RadioState::Off, 0),
        _ => svc().map_or((RadioState::Off, 0), |s| s.radio()),
    };
    Radio { lora, freq_khz, airplane: radios::get().airplane() }
}

/// Give the session its slots, once.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn attach(s: &mut Session) {
    if s.lora_attached() {
        return;
    }
    if let Some(b) = block() {
        // SAFETY: zeroed memory is an empty `Slots`; the session is the slots' only holder from here on (see `svc`).
        s.lora_attach(unsafe { &mut *core::ptr::addr_of_mut!((*b).slots) });
    }
}

/// The service's side of `ColdBlk::call` for id `LORA`.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn call(c: &ConnInfo, buf: &mut [u8; MSG_MAX], len: usize) -> SvcOut {
    match svc() {
        Some(s) => {
            name_sender(s, c);
            s.call(id::LORA, c, buf, len, Moved::NONE, false)
        }
        None => SvcOut::Fail(lichen_abi::err::EAGAIN),
    }
}

/// Which app a connection that may send belongs to, for its airtime account (#974): the launch's book says, never the
/// app. One the book has no name for (a child process) is left on the shared account.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn name_sender(s: &mut LoraSvc, c: &ConnInfo) {
    if c.caps & lichen_abi::manifest::cap::LORA == 0 {
        return;
    }
    let mut name = [0; lichen_abi::svc::blk::APP_MAX];
    let n = crate::prod::plaunch::app_name(c.pid, &mut name).unwrap_or(0);
    let name = name.get(..n).and_then(|n| core::str::from_utf8(n).ok()).filter(|n| !n.is_empty());
    s.sender(c.conn, c.pid, name);
}

/// A connection to the service ended.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn closed(c: &ConnInfo) {
    if PTR.load(Relaxed) != 0
        && let Some(s) = svc()
    {
        s.closed(id::LORA, c);
    }
}

/// Whether the link should be polled at full speed now.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn hot(now_ms: u32) -> bool {
    HOT_UNTIL.load(Relaxed).wrapping_sub(now_ms) < (1 << 31)
}

fn prio(p: abi::Prio) -> link::Prio {
    match p {
        abi::Prio::Message => link::Prio::Message,
        abi::Prio::Path => link::Prio::Path,
        abi::Prio::Advert => link::Prio::Advert,
    }
}

fn refusal(r: link::TxRefusal) -> abi::Refusal {
    match r {
        link::TxRefusal::Policy => abi::Refusal::Policy,
        link::TxRefusal::Airtime => abi::Refusal::Airtime,
        link::TxRefusal::Busy => abi::Refusal::Busy,
        link::TxRefusal::Off => abi::Refusal::Off,
        link::TxRefusal::TooLong => abi::Refusal::TooLong,
        link::TxRefusal::Failed => abi::Refusal::Failed,
    }
}

fn params_to_link(p: abi::Params) -> link::RadioParams {
    link::RadioParams { freq_khz: p.freq_khz, bw_hz: p.bw_hz, sf: p.sf, cr: p.cr, tx_dbm: p.tx_dbm }
}

fn params_from_link(p: link::RadioParams) -> abi::Params {
    abi::Params { freq_khz: p.freq_khz, bw_hz: p.bw_hz, sf: p.sf, cr: p.cr, tx_dbm: p.tx_dbm }
}

fn params_refusal(r: link::ParamsRefusal) -> abi::ParamsRefusal {
    match r {
        link::ParamsRefusal::Band => abi::ParamsRefusal::Band,
        link::ParamsRefusal::Range => abi::ParamsRefusal::Range,
        link::ParamsRefusal::Busy => abi::ParamsRefusal::Busy,
    }
}

/// The saved preset, as the service wants it: None when nothing is saved or it is not valid today.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn load_saved() -> Option<abi::Params> {
    let mut v = [0u8; lichen_abi::svc::system::VALUE_MAX];
    let n = crate::prod::system::stored_kernel(PRESET_KEY, &mut v)?;
    link::RadioParams::from_saved(&v[..n]).map(params_from_link)
}

/// Keeps what the C6 took: the default is stored as nothing.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn save_preset(p: &link::RadioParams) {
    let ok = if *p == link::RadioParams::DEFAULT {
        crate::prod::system::save_kernel(PRESET_KEY, &[])
    } else {
        crate::prod::system::save_kernel(PRESET_KEY, &p.to_saved())
    };
    if !ok {
        kprintln!("lora: preset not saved");
    }
}

fn sweep_refusal(r: link::SweepRefusal) -> abi::SweepRefusal {
    match r {
        link::SweepRefusal::Off => abi::SweepRefusal::Off,
        link::SweepRefusal::Fault => abi::SweepRefusal::Fault,
        link::SweepRefusal::Band => abi::SweepRefusal::Band,
        link::SweepRefusal::Range => abi::SweepRefusal::Range,
        link::SweepRefusal::Busy => abi::SweepRefusal::Busy,
        link::SweepRefusal::TooSoon => abi::SweepRefusal::TooSoon,
        link::SweepRefusal::Timeout => abi::SweepRefusal::Timeout,
    }
}

// the byte goes from the link to the apps as it is
const _: () = assert!(link::SWEEP_NO_LEVEL == abi::SWEEP_NO_LEVEL);

/// What the C6 said about sweeps (#954) to the service: that it knows them, or how one ended (one log line).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn take_sweep(s: &mut Session, svc: &mut LoraSvc) {
    let Some(w) = s.lora_sweep_take() else { return };
    let end = match w.end {
        link::SweepEnd::Idle => None,
        link::SweepEnd::Refused(r) => {
            kprintln!("lora: sweep refused, {r:?}");
            Some(Err(sweep_refusal(r)))
        }
        link::SweepEnd::Done => {
            // a level is -v / 2 dBm: the largest byte is the quietest step
            let real = || w.levels.iter().copied().filter(|&v| v != link::SWEEP_NO_LEVEL);
            let (n, none, ms) = (w.levels.len(), w.levels.len() - real().count(), w.took_ms);
            match real().max().zip(real().min()) {
                Some((q, l)) => {
                    kprintln!(
                        "lora: sweep done, {n} steps, {ms} ms, -{} to -{} dBm, {none} without a level",
                        q / 2,
                        l / 2
                    )
                }
                None => kprintln!("lora: sweep done, {n} steps, {ms} ms, no level at all"),
            }
            // every level as the C6 sent it (-v / 2 dBm). A `sweep-trace` C6 (#954) sends the levels over time, 0 for a
            // chip not in receive, and names its receiver set-up in the step
            #[cfg(feature = "sys-dev")]
            kprintln!("lora: sweep levels, step {} kHz: {:?}", w.plan.step_khz, w.levels);
            let (took_ms, start_khz, step_khz) = (w.took_ms, w.plan.start_khz, w.plan.step_khz);
            Some(Ok(Measured { took_ms, start_khz, step_khz, levels: w.levels }))
        }
    };
    svc.on_sweep(end, w.wait_ms);
}

fn state(s: link::RadioState) -> abi::RadioState {
    match s {
        link::RadioState::Off => abi::RadioState::Off,
        link::RadioState::Ready => abi::RadioState::Ready,
        link::RadioState::Fault => abi::RadioState::Fault,
    }
}

/// What the C6 reported (the session's events): the answer to a frame, what went on air, and the meter.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn on_event(e: HostEvent) {
    if PTR.load(Relaxed) == 0 {
        return;
    }
    let Some(svc) = svc() else { return };
    match e {
        HostEvent::LoraAck { seq, status } => svc.on_ack(seq, status.map_err(refusal)),
        HostEvent::LoraDone { seq, airtime_us } => svc.on_done(seq, airtime_us),
        HostEvent::LoraAirtime(a) => {
            let st = state(a.state);
            if LOGGED.swap(st as u32, Relaxed) != st as u32 {
                kprintln!("lora: radio {:?}, cap {} permille", a.state, a.region_cap_pm);
            }
            svc.on_status(abi::Info {
                state: st,
                region_cap_pm: a.region_cap_pm,
                window_s: a.window_s,
                used_ms: a.mesh.used_ms,
                left_ms: a.mesh.left_ms,
            });
        }
        HostEvent::LoraParams { status, params } => {
            use lichen_kcore::lorasvc::ParamsOutcome;
            let (what, ok) = match svc.on_params(status.map_err(params_refusal), params_from_link(params)) {
                ParamsOutcome::Report => return,
                ParamsOutcome::Boot(r) => ("saved", r.is_ok()),
                ParamsOutcome::App(r) => ("asked", r.is_ok()),
            };
            // one line for every outcome (cold code is nearly full in the dev images): the parameters in force after it
            kprintln!(
                "lora: {what} preset {}: {} kHz, {} Hz, SF{}, CR 4/{}, {} dBm in force",
                if ok { "taken" } else { "refused" },
                params.freq_khz,
                params.bw_hz,
                params.sf,
                params.cr,
                params.tx_dbm
            );
        }
        _ => {}
    }
}

/// One serve pass after the session's poll: the link state to the service, then one frame each way.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn pump(s: &mut Session, now_ms: u32) {
    // The block is taken once the C6 offers the channel (or an app calls first); an older C6 image never costs the memory.
    if PTR.load(Relaxed) == 0 && !(s.is_up() && s.lora_on()) {
        return;
    }
    let Some(svc) = svc() else { return };
    attach(s);
    // here and not in `on_event`, which runs inside the session's dispatch (a deep stack); before the link check, so a
    // preset taken just before the link drops is still written
    if let Some(p) = svc.save_due(now_ms) {
        save_preset(&params_to_link(p));
    }
    let up = s.is_up() && s.lora_on();
    svc.set_link(up);
    if up != WAS_UP.swap(up, Relaxed) && up {
        ASK.store(true, Relaxed);
        svc.session_started(now_ms, load_saved());
    }
    if !up {
        LOGGED.store(0xFF, Relaxed);
        return;
    }
    if svc.tick(now_ms) {
        kprintln!("lora: no answer to the saved preset");
    }
    take_sweep(s, svc);
    let mut moved = false;
    if let Some(h) = s.lora_take() {
        // a frame longer than 255 cannot arrive (the session bounds it); a refused one is dropped, never kept
        let _ = svc.on_rx(h.rssi_dbm, h.snr_q4, h.frame);
        s.lora_release();
        moved = true;
    }
    // the mode first: a frame must never overtake the `Radio` body that allows it
    let rx = svc.wants_rx();
    let due =
        ASK.load(Relaxed) || rx != SENT_RX.load(Relaxed) || now_ms.wrapping_sub(LAST_METER.load(Relaxed)) >= METER_MS;
    if due {
        let mode = if rx { link::RadioMode::Rx } else { link::RadioMode::Off };
        if s.lora_radio(mode).is_ok() {
            ASK.store(false, Relaxed);
            SENT_RX.store(rx, Relaxed);
            LAST_METER.store(now_ms, Relaxed);
            moved = true;
        }
    } else if let Some(p) = svc.peek_params() {
        // the saved preset at the start of a session, or an app's request: the kernel mirrors the C6's check to answer at
        // once; the C6 decides in earnest
        match params_to_link(p).check() {
            Err(r) => svc.refuse_params(params_refusal(r)),
            Ok(()) => {
                if s.lora_params(params_to_link(p)).is_ok() {
                    svc.took_params();
                    moved = true;
                }
            }
        }
    } else if let Some(t) = svc.peek_tx() {
        let (id, n) = (t.id, t.frame().len());
        // class 0 is fixed in the session; the frame goes out as the app handed it over
        if s.lora_send(id, prio(t.prio()), t.frame()).is_ok() {
            svc.took_tx(id);
            kprintln!("lora: frame {id} to the c6, {n} bytes");
            moved = true;
        }
    } else if svc.wants_sweep() && s.lora_sweep(link::SweepPlan::BAND).is_ok() {
        svc.took_sweep();
        moved = true;
    }
    if moved {
        HOT_UNTIL.store(now_ms.wrapping_add(HOT_MS), Relaxed);
    }
}
