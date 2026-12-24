//! The settings dev commands (#757, feature `sys-dev`: a dev kernel image, `kernel-sys-dev.bin`, never the prod image;
//! check.sh keeps its symbols and texts out of every other image). UART0 lines `setting get|set ...`
//! (`lichen_kcore::setcmd`) go to the system service as requests from a synthetic connection holding the caps the
//! line names (0 by default), through the same `SystemSvc::call` and capability gate the router uses; every other
//! line goes to the #660 console (`diag::line`). The synthetic caps are why this is dev only: prod proves the gate
//! with a real app's manifest (#634).
//!
//! Replies, one line each: `setting get key=<k> caps=<hex> value=<v>`, `setting set key=<k> caps=<hex> ok`, or
//! `setting <verb> key=<k> caps=<hex> err=<errno>` (EPERM -1, ENOENT -2, EROFS -30, ...).
//!
//! #836: `fs ...` is the storage dev words (`prod::jobcmd`, `lichen_kcore::fscmd`): check, format, upload.
//!
//! #734: `c6up ...` (`lichen_kcore::c6upcmd`, images with the C6 manager): a full C6 image from the card or a USB
//! upload into the C6 slot the other P4 slot pairs with (`c6::mgr::cold`).
//!
//! #844: `key <key> [down|up|tap]` and `keys <key>...` (`lichen_kcore::keycmd`) inject key events into the input service
//! as if from the keyboard, origin Injected (never a hand-only consumer): reply `key ok n=<edges>` or `key err
//! reason=<r>`. `power off|reboot` book a POWER request. The first pass prints `sysdev: console ready` (preceded at boot
//! by `sysdev: dev console follows`), and `sysdev: focus ready` (#848) when Home first holds the keyboard focus; the
//! bench's `--send` waits for both.
//!
//! #764: `time get` and `time set <unix s> manual|net|netauth [caps=<hex>]` (TIME_SET is `caps=200`); reply
//! `time ok state=.. source=.. utc_s=.. unc_us=.. mono_us=..` (state and source as `abi::svc::system` numbers) or
//! `time err errno=..`. The `time` words are in a `dev-clock` image only (#944).
#![cfg(feature = "sys-dev")]

use crate::global::Global;
use crate::kreplyln;
use crate::platform::hw;
#[cfg(feature = "dev-clock")]
use lichen_abi::msg::decode;
use lichen_abi::msg::{encode, MSG_MAX};
#[cfg(feature = "dev-clock")]
use lichen_abi::svc::system::Reply;
use lichen_abi::svc::system::{setting_reply, Request};
use lichen_kcore::console::{Feed, LineAssembler, LINE_MAX};
use lichen_kcore::input::{KeyEvent, Origin, Queue, Raw};
use lichen_kcore::ipc::{ConnInfo, SvcOut};
use lichen_kcore::keycmd;
#[cfg(feature = "dev-clock")]
use lichen_kcore::setcmd::TimeCmd;
use lichen_kcore::setcmd::{self, SetCmd};

#[cfg(feature = "c6-dev")]
compile_error!("sys-dev and c6-dev both read UART0: build them as separate images");
#[cfg(feature = "c6-link-bench")]
compile_error!("sys-dev and c6-link-bench both read UART0: build them as separate images");

const RX_BURST: usize = 64;

/// The words `setting`, `fs` and `pkg` are in every image but the Bluetooth one (#873), whose rows need none of them: they take
/// the KCOLD that the Bluetooth library needs there. The storage words' module (`prod::jobcmd`) is not built in it either.
const STORE_WORDS: bool = cfg!(not(feature = "dev-bt"));

static RX: Global<LineAssembler> = Global::new(LineAssembler::new_lenient_lead());

/// Injected key events (#844) waiting for the input service's pump: 4 full batches.
const INJECT_MAX: usize = 64;
static INJECT: Global<Queue<INJECT_MAX>> = Global::new(Queue::new());
/// The console has served a pass: the bench's `--send` waits for the line this prints (#844).
static SERVING: Global<bool> = Global::new(false);

/// The first pass that saw a focus owner has printed its line (#848).
static FOCUS_SEEN: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Prints `sysdev: focus ready` once, the first pass the compositor names a focus owner (Home, the shell): keys sent
/// before it are dropped for want of a recipient (#847), so the bench waits for this line, not a fixed delay.
pub fn focus_ready(owner: Option<u32>) {
    use core::sync::atomic::Ordering;
    if owner.is_some() && !FOCUS_SEEN.swap(true, Ordering::Relaxed) {
        kreplyln!("sysdev: focus ready");
    }
}

/// The oldest injected key event, for `prod::input`'s pump, which feeds them like the keyboard's own (origin Injected).
pub fn inject_pop() -> Option<Raw> {
    // SAFETY: core 0's serve loop is the only caller, outside any other borrow of the queue.
    unsafe { INJECT.get() }.pop()
}

/// UART0 for this pass: setting lines here, the rest to the #660 console. Core 0's serve loop only.
pub fn console_poll() {
    // SAFETY: core 0's serve loop is the only caller and the reference ends with this call.
    let rx = unsafe { RX.get() };
    // SAFETY: as above.
    let serving = unsafe { SERVING.get() };
    if !*serving {
        *serving = true;
        // The line the bench waits for before its first word: the console reads UART0 from here on.
        kreplyln!("sysdev: console ready");
    }
    #[cfg(feature = "dev-screen")]
    if crate::prod::shot::active() {
        // a capture in progress sends a few rows a pass (#916)
        let _ = crate::prod::shot::step_cold();
    }
    for _ in 0..RX_BURST {
        let Some(c) = hw::uart::get_byte() else { return };
        let mut line = [0u8; LINE_MAX];
        let n = match rx.feed(c) {
            Feed::Pending => continue,
            Feed::Error(e) => {
                crate::diag::line(Err(e.reason()));
                continue;
            }
            Feed::Line(l) if is_word(l) => {
                line[..l.len()].copy_from_slice(l.as_bytes());
                l.len()
            }
            Feed::Line(l) => {
                crate::diag::line(Ok(l));
                continue;
            }
        };
        // NotReady (no cold blob): the word is not acted on, and says so like every other one (#856).
        if command_cold(line.as_ptr(), n).is_err() {
            crate::diag::no_cold_code();
        }
    }
}

/// A line this console answers itself.
fn is_word(l: &str) -> bool {
    (STORE_WORDS && setcmd::is_setting(l))
        || setcmd::is_power(l)
        || keycmd::is_key(l)
        || (STORE_WORDS && l.starts_with("fs "))
        // #640 publishers' trust store, dispatched in `command` under the same feature (#906)
        || (cfg!(feature = "blk") && STORE_WORDS && lichen_kcore::pkgcmd::is_pkg(l))
        || (cfg!(feature = "dev-clock") && setcmd::is_time(l))
        // resident: a prefix test, the parser itself is cold (#734)
        || (cfg!(feature = "dev-c6up") && l.starts_with("c6up "))
        || (cfg!(feature = "dev-p4up") && l.starts_with("p4up "))
        || (cfg!(feature = "dev-wifi") && l.starts_with("wifi "))
        || (cfg!(feature = "dev-bt") && l.starts_with("bt "))
        // #916: a prefix test, resident; the grammar is `lichen_kcore::fbcap`'s, run in cold code
        || (cfg!(feature = "dev-screen") && (l == "screen" || l.starts_with("screen ")))
}

// The dev words' parsing, requests and replies are cold code (#842, #844): a person typing a line, never a fast path. Only
// the UART byte loop and the line assembler stay resident, which is what lets this console share an image with prod's
// bundle (`sys-dev-prod`) inside the LOAD window.
crate::kcold_fn!(7, __kcold_entry_7, command_cold(line: *const u8, n: usize) -> () {
    // SAFETY: `console_poll` passes its own line buffer, valid for `n` bytes of the text the assembler checked, for this call.
    let line = unsafe { core::slice::from_raw_parts(line, n) };
    command(core::str::from_utf8(line).unwrap_or(""))
});

/// One setting line, answered.
#[inline(never)]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn command(line: &str) {
    if setcmd::is_power(line) {
        return power(line);
    }
    if keycmd::is_key(line) {
        return key(line);
    }
    if STORE_WORDS && line.starts_with("fs ") {
        return fs(line);
    }
    #[cfg(feature = "dev-screen")]
    if lichen_kcore::fbcap::is_screen(line) {
        return crate::prod::shot::start(line);
    }
    // #640: the app publishers' trust store
    #[cfg(all(feature = "blk", not(feature = "dev-bt")))]
    if lichen_kcore::pkgcmd::is_pkg(line) {
        return crate::prod::jobcmd::pkg_word(line);
    }
    #[cfg(feature = "dev-clock")]
    if setcmd::is_time(line) {
        return time(line);
    }
    // #734: the C6 full-image install's words, in an image with `dev-c6up` (#909)
    #[cfg(feature = "dev-c6up")]
    if lichen_kcore::c6upcmd::is_c6up(line) {
        return crate::c6::install_word(line);
    }
    // #871: the Wi-Fi bench words (`dev-wifi`, #909)
    #[cfg(feature = "dev-wifi")]
    if lichen_kcore::wificmd::is_wifi(line) {
        return crate::c6::cold::wifi::word(line);
    }
    // #873: the C6's Bluetooth controller
    #[cfg(feature = "dev-bt")]
    if lichen_kcore::btcmd::is_bt(line) {
        return crate::c6::cold::bt::word(line);
    }
    // #640: the P4 slot update's words (`dev-p4up`, #909)
    #[cfg(feature = "dev-p4up")]
    if lichen_kcore::p4upcmd::is_p4up(line) {
        return crate::p4up::word(line);
    }
    if !STORE_WORDS {
        return; // `is_word` let no other line in
    }
    let cmd = match setcmd::parse(line) {
        Ok(c) => c,
        Err(reason) => {
            kreplyln!("err reason={reason}");
            return;
        }
    };
    let (verb, key, caps, req) = match cmd {
        SetCmd::Get { key, caps } => ("get", key, caps, Request::SettingGet { key }),
        SetCmd::Set { key, value, caps } => ("set", key, caps, Request::SettingSet { key, value: value.as_bytes() }),
    };
    let mut buf = [0u8; MSG_MAX];
    let Ok(n) = encode(&req, 1, &mut buf) else {
        kreplyln!("err reason=encode");
        return;
    };
    let c = ConnInfo { conn: 0, client: 0, pid: 0, badge: 0, caps };
    let out = crate::prod::system::call(&c, &mut buf, n);
    match out {
        SvcOut::Reply { len, .. } => match setting_reply(&buf[..len as usize]) {
            Ok(Ok(Some(value))) => {
                let v = core::str::from_utf8(value).unwrap_or("<binary>");
                kreplyln!("setting {verb} key={key} caps={caps:#x} value={v}");
            }
            Ok(Ok(None)) => kreplyln!("setting {verb} key={key} caps={caps:#x} ok"),
            _ => kreplyln!("setting {verb} key={key} caps={caps:#x} err=reply"),
        },
        SvcOut::Fail(e) => kreplyln!("setting {verb} key={key} caps={caps:#x} err={e}"),
        SvcOut::Hold => kreplyln!("setting {verb} key={key} caps={caps:#x} err=held"),
    }
}

/// One storage line (#836): `prod::jobcmd`, in an image that has the card.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn fs(line: &str) {
    #[cfg(all(feature = "blk", not(feature = "dev-bt")))]
    crate::prod::jobcmd::command(line);
    #[cfg(any(not(feature = "blk"), feature = "dev-bt"))]
    {
        let _ = line;
        kreplyln!("fs err reason=nocard");
    }
}

/// One power line: a POWER request through the system service as the owner's console (caps POWER), so the capability
/// gate and the wire are the app path's; the sequence itself runs from the serve pass once the reply is out.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn power(line: &str) {
    let Ok(op) = setcmd::parse_power(line) else {
        kreplyln!("power err reason=bad_power");
        return;
    };
    let mut buf = [0u8; MSG_MAX];
    let Ok(n) = encode(&Request::Power { op }, 1, &mut buf) else {
        kreplyln!("power err reason=encode");
        return;
    };
    let c = ConnInfo { conn: 0, client: 0, pid: 0, badge: 0, caps: lichen_abi::manifest::cap::POWER };
    // The errno says why a booking was refused (EBUSY: an equal or stronger op is booked already, -19: no cold code).
    match crate::prod::system::call(&c, &mut buf, n) {
        SvcOut::Reply { .. } => kreplyln!("power ok"),
        SvcOut::Fail(e) => kreplyln!("power err errno={e}"),
        SvcOut::Hold => kreplyln!("power err reason=held"),
    }
}

/// One wall clock line (#764): TIME_GET or TIME_SET through the system service from a connection holding `caps`, so
/// the bench sees both a refused setter and a permitted one. The reply names the monotonic clock beside it.
#[cfg(feature = "dev-clock")]
#[inline(never)]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn time(line: &str) {
    let (req, caps) = match setcmd::parse_time(line) {
        Ok(TimeCmd::Lp { arm }) => return time_lp(arm),
        Ok(TimeCmd::Get) => (Request::TimeGet, 0),
        Ok(TimeCmd::Set { utc_s, source, uncertainty_us, caps }) => {
            (Request::TimeSet { utc_us: utc_s.saturating_mul(1_000_000), source, uncertainty_us }, caps)
        }
        Err(reason) => {
            kreplyln!("time err reason={reason}");
            return;
        }
    };
    let mut buf = [0u8; MSG_MAX];
    let Ok(n) = encode(&req, 1, &mut buf) else {
        kreplyln!("time err reason=encode");
        return;
    };
    let c = ConnInfo { conn: 0, client: 0, pid: 0, badge: 0, caps };
    match crate::prod::system::call(&c, &mut buf, n) {
        SvcOut::Reply { len, .. } => match decode::<Reply>(&buf[..len as usize]) {
            Ok((_, Ok(Reply::Time(t) | Reply::TimeSet(t)))) => kreplyln!(
                "time ok state={} source={} utc_s={} unc_us={} mono_us={}",
                t.state as u32,
                t.source as u32,
                t.utc_us / 1_000_000,
                t.uncertainty_us,
                crate::timebase::now_us()
            ),
            _ => kreplyln!("time err reason=reply"),
        },
        SvcOut::Fail(e) => kreplyln!("time err errno={e}"),
        SvcOut::Hold => kreplyln!("time err reason=held"),
    }
}

/// `time lp [arm]` (#764 spike): whether the LP SRAM words and the LP timer counter carried across the last reset. The bench
/// arms, resets (`power reboot`, or a watchdog reset) and reads again: `kept=1` and `now_ticks` beyond `armed_ticks`.
#[cfg(feature = "dev-clock")]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn time_lp(arm: bool) {
    let r = if arm { hw::lpret::arm() } else { hw::lpret::read() };
    kreplyln!(
        "time lp ok kept={} arms={} armed_ticks={} now_ticks={} mono_us={}",
        u32::from(r.kept),
        r.arms,
        r.armed_ticks,
        r.now_ticks,
        crate::timebase::now_us()
    );
}

/// One key line (#844): its edges into the injected queue, in order, all or none; the reply says how many.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn key(line: &str) {
    let edges = match keycmd::parse(line) {
        Ok(e) => e,
        Err(reason) => {
            kreplyln!("key err reason={reason}");
            return;
        }
    };
    let t_ms = (crate::timebase::now_us() / 1000) as u32;
    // SAFETY: core 0's serve loop is the only caller (see `inject_pop`).
    let q = unsafe { INJECT.get() };
    let n = edges.as_slice().len();
    if INJECT_MAX - q.len() < n {
        kreplyln!("key err reason=full");
        return;
    }
    for e in edges.as_slice() {
        q.push(KeyEvent { code: e.code, pressed: e.pressed, origin: Origin::Injected, t_ms });
    }
    kreplyln!("key ok n={n}");
}
