//! Prod's C6 link (#794, #825): the `lichen_link_host::Session` over `wire`, driven from core 0's serve loop, with the
//! backlight channel as its first user. All of it is cold code (KCOLD) behind one entry. The link is never waited for:
//! boot and the services do not depend on it, and a C6 that never answers costs one short probe every few seconds.
//! GOOD does not wait for the link either; only a trial pair's GOOD waits for the C6 manager's verdict (#734, `c6gate`),
//! to which the link's HELLO is one input. The radio channels and the C6 manager (#734) take the same session: the
//! Wi-Fi station's control bodies (#770) go through `cold::wifi`.
use super::wire::{self, Essl};
use crate::global::Global;
use crate::kprintln;
use crate::sdhost;
use crate::timebase::now_us;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering::Relaxed};
use lichen_abi::svc::system::LinkState;
use lichen_kcore::backlight::{Delivery, Levels};
use lichen_link_host::session::DownWhy;
use lichen_link_host::{HostEvent, Session, BL_GET, BL_SET};

/// Once up and with nothing to send, the slave's counters are read this often: the link's heartbeat is a second.
const IDLE_POLL_US: u64 = 10_000;
/// The first card probe: the C6 boots its firmware after the release at power-on.
const FIRST_PROBE_US: u64 = wire::BOOT_WAIT_US + 100_000;
const BUILD_ID: u32 = 0x4C4B_0001;

struct Net {
    session: Session,
    card: wire::Card,
    bufs: Option<wire::Bufs>,
    light: Delivery,
    next_us: u64,
}

/// In .bss, written at the first pass: a `Session` with its buffers is 5 KB.
static NET: Global<MaybeUninit<Net>> = Global::new(MaybeUninit::uninit());
static NET_SET: AtomicBool = AtomicBool::new(false);
/// What `state` and `screen_dark` answer, for the resident side.
static STATE: AtomicU8 = AtomicU8::new(0);
static DARK: AtomicBool = AtomicBool::new(false);
/// The C6 manager's view of the HELLO (#734): how often the link came up, and the peer build the last one named.
static UPS: AtomicU32 = AtomicU32::new(0);
static PEER: AtomicU32 = AtomicU32::new(0);

/// The link as SYSTEM's C6_STATUS reports it.
pub fn state() -> LinkState {
    match STATE.load(Relaxed) {
        1 => LinkState::Booting,
        2 => LinkState::Up,
        _ => LinkState::Off,
    }
}

/// (times the link came up since boot, the C6 build id of the last HELLO): the C6 manager's identity check (#734).
#[cfg_attr(not(feature = "c6-mgr"), allow(dead_code))]
pub fn peer() -> (u32, u32) {
    (UPS.load(Relaxed), PEER.load(Relaxed))
}

/// The C6 said the screen backlight is off.
pub fn screen_dark() -> bool {
    DARK.load(Relaxed)
}

crate::kcold_fn!(9, __kcold_entry_9, cold(screen: u32, keyboard: u32) -> () {
    step(Levels { screen: screen as u8, keyboard: keyboard as u8 })
});

/// One serve pass, with the backlight levels wanted now. Nothing happens before the cold code is installed.
pub fn poll(want: Levels) {
    let _ = cold(want.screen as u32, want.keyboard as u32);
}

fn net() -> &'static mut Net {
    // SAFETY: core 0's serve loop only (`cold`'s one caller), one pass at a time; written once before it is read.
    unsafe {
        let n = NET.get();
        if !NET_SET.load(Relaxed) {
            // Field by field into the static: a `Net` built by value is a 5-9 KB frame under the cold entry, on core 0's
            // 16 KB stack (stack-depth check).
            let p = n.as_mut_ptr();
            Session::init_in_place(core::ptr::addr_of_mut!((*p).session), BUILD_ID);
            core::ptr::addr_of_mut!((*p).card).write(wire::Card::new(FIRST_PROBE_US));
            core::ptr::addr_of_mut!((*p).bufs).write(wire::bufs());
            core::ptr::addr_of_mut!((*p).light).write(Delivery::new());
            core::ptr::addr_of_mut!((*p).next_us).write(0);
            // Slot 1's pads; the card probe routes them again with its bus width.
            let _ = crate::platform::hw::sdio::route_pins(crate::platform::hw::sdmmc::Width::One);
            STATE.store(1, Relaxed);
            NET_SET.store(true, Relaxed);
        }
        n.assume_init_mut()
    }
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn step(want: Levels) {
    // the owner's radio switches first (#952): nothing below starts a radio before they are read
    let now = now_us();
    super::cold::radios::refresh((now / 1000) as u32);
    let n = net();
    let asking = n.session.is_up() && n.light.due(want).is_some();
    #[cfg(feature = "c6-mgr")]
    let hot = super::cold::netlink::hot((now / 1000) as u32) || super::cold::lora::hot((now / 1000) as u32);
    #[cfg(not(feature = "c6-mgr"))]
    let hot = false;
    if n.session.is_up() && !asking && !hot && now < n.next_us {
        return;
    }
    n.next_us = now.saturating_add(IDLE_POLL_US);
    let (Some(bufs), Ok(h)) = (n.bufs.as_ref(), sdhost::host()) else {
        STATE.store(0, Relaxed);
        return;
    };
    if h.is_dead() {
        STATE.store(0, Relaxed);
        return;
    }
    if asking && n.session.request_backlight(&[BL_SET, want.screen, want.keyboard]).is_ok() {
        n.light.asked(want);
    }
    let entropy = (now as u32).wrapping_mul(2_654_435_761).rotate_left(11) ^ (now >> 7) as u32;
    #[cfg(feature = "c6-mgr")]
    super::cold::lora::before_poll(&mut n.session);
    super::cold::wifi::before_poll(&mut n.session);
    n.session.poll(&mut Essl { h, card: &mut n.card, bufs }, (now / 1000) as u32, entropy);
    while let Some(e) = n.session.pop_event() {
        on_event(n, e);
    }
    super::cold::wifi::tick(&mut n.session, (now / 1000) as u32);
    #[cfg(feature = "c6-mgr")]
    super::cold::netlink::pump(&mut n.session, (now / 1000) as u32);
    #[cfg(feature = "c6-mgr")]
    super::cold::lora::pump(&mut n.session, (now / 1000) as u32);
    #[cfg(feature = "dev-bt")]
    super::cold::bt::pump(&mut n.session);
    DARK.store(n.light.dark(), Relaxed);
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn on_event(n: &mut Net, e: HostEvent) {
    match e {
        HostEvent::Up { peer_build } => {
            // a device that only answered the minor-2 HELLO runs an image older than this P4 (#899): no Wi-Fi, LoRa or net
            let old = if n.session.compat() { ", minor-2 contract (stale c6rec)" } else { "" };
            kprintln!("c6: link up, firmware {peer_build:#010x}{old}");
            n.card.healthy();
            n.light.lost();
            STATE.store(2, Relaxed);
            PEER.store(peer_build, Relaxed);
            UPS.fetch_add(1, Relaxed);
            super::cold::wifi::link_up(&mut n.session);
        }
        HostEvent::Down(why) => {
            // only a link that was up is news: a C6 that never answers would repeat this for good
            if STATE.swap(1, Relaxed) == 2 {
                kprintln!("c6: link down ({})", reason(why));
            }
            n.light.lost();
            super::cold::wifi::link_down();
            #[cfg(feature = "dev-bt")]
            super::cold::bt::link_down();
        }
        HostEvent::Wifi(st) => super::cold::wifi::status(&mut n.session, st, (now_us() / 1000) as u32),
        HostEvent::WifiScan(st) => {
            super::cold::wifi::scan_done(st);
            #[cfg(feature = "sys-dev")]
            kprintln!("c6 wifi: scan {st:?} n={}", n.session.scan().len());
        }
        #[cfg(feature = "dev-bt")]
        HostEvent::Bt(b) => super::cold::bt::said(&mut n.session, b),
        // [op, status, screen %, keyboard %]: status 0 is done, and the levels are the PWM's read back
        HostEvent::Backlight([op, status, screen, keyboard]) => {
            if status == 0 && op & !0x80 != BL_GET {
                n.light.replied(Levels { screen, keyboard });
                kprintln!("kernel: backlight: applied screen={screen} keyboard={keyboard}");
            } else {
                kprintln!("kernel: backlight: refused by the c6, status={status}");
            }
        }
        #[cfg(feature = "c6-mgr")]
        e if e.is_lora() => super::cold::lora::on_event(e),
        _ => {}
    }
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn reason(w: DownWhy) -> &'static str {
    match w {
        DownWhy::Bus => "bus",
        DownWhy::PeerLost => "peer lost",
        DownWhy::HelloTimeout => "no hello",
        DownWhy::Refused => "refused",
        DownWhy::BadFrame => "bad frame",
        DownWhy::Stuck => "stuck",
    }
}

/// Runs `f` on the session (the Wi-Fi bench words and the system service's Wi-Fi ops, #863); None before the link's first
/// pass has set it up.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn with_session<R>(f: impl FnOnce(&mut Session) -> R) -> Option<R> {
    if !NET_SET.load(Relaxed) {
        return None;
    }
    // Not `net()`: its first-time construction builds the whole `Net` on the stack (7.8 KB), which would sit under the
    // console word's frames and overrun core 0's 16 KB (the stack-depth check, sys-dev-prod).
    // SAFETY: NET_SET is true, so `net()` wrote it; core 0's serve loop only, one pass at a time, as `net()`.
    Some(f(unsafe { &mut NET.get().assume_init_mut().session }))
}
