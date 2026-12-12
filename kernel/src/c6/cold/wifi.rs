//! The P4's side of the C6 Wi-Fi station (#770): what the kernel wants of it at every link-up, and what it last
//! reported (NET_STATUS). The wifi-bench image wants the bench network from LICHEN_WIFI_FILE; every other image wants
//! none and says so (LEAVE), so a C6 left joined by an earlier image goes quiet.
//!
//! No SSID, passphrase, BSSID or MAC is ever printed (bench logs are quoted in public issues): the state, channel, RSSI,
//! counters and the driver's reason code only.
use crate::global::Global;
use crate::kprintln;
use core::sync::atomic::{AtomicI8, AtomicU8, Ordering::Relaxed};
use lichen_abi::svc::system::{Net, WifiState};
use lichen_kcore::wifipolicy::{self as wp, Act, Policy};
use lichen_link::wifi::{Request, StaState, Status};
use lichen_link_host::Session;

#[cfg(feature = "wifi-bench")]
mod creds {
    // SSID and PSK, written by build.rs from LICHEN_WIFI_FILE (empty in every other image, and then not compiled in).
    include!(concat!(env!("OUT_DIR"), "/wifi-creds.rs"));
}

/// The bench image's marker: check.sh finds it in kernel-wifi-bench and refuses it anywhere else.
#[cfg(feature = "wifi-bench")]
#[used]
static WIFI_BENCH_MARKER: &str = "LICHEN-WIFI-BENCH-BUILD";

/// The station's last report (`StaState` as u8) and RSSI; Off while the link is down (nothing is known then).
static STATE: AtomicU8 = AtomicU8::new(StaState::Off as u8);
static RSSI: AtomicI8 = AtomicI8::new(0);
/// The station's MAC from its last report (the C6's own address; never printed). Zero until one was seen.
#[cfg(feature = "c6-mgr")]
static MAC: [core::sync::atomic::AtomicU8; 6] = [const { AtomicU8::new(0) }; 6];

#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
fn wanted() -> Request {
    #[cfg(feature = "wifi-bench")]
    if let Some(c) = lichen_link::wifi::Creds::new(creds::SSID, creds::PSK) {
        return Request::Join(c);
    }
    Request::Leave
}

/// The P4's policy (#871): the wish, the resend at link-up, the give-up after repeated auth failures.
static POLICY: Global<Policy> = Global::new(Policy::new());
static WISH_SET: AtomicU8 = AtomicU8::new(0);

fn policy() -> &'static mut Policy {
    // SAFETY: core 0's serve loop only (prodlink's cold step and the console's cold command, one at a time).
    unsafe { POLICY.get() }
}

/// What the policy decided, sent to the C6.
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
fn apply(s: &mut Session, act: Act) {
    if !s.wifi_on() {
        return;
    }
    match act {
        Act::Nothing => {}
        Act::Join => {
            let _ = s.request_wifi(&wanted());
        }
        Act::Leave => {
            let _ = s.request_wifi(&Request::Leave);
        }
    }
}

/// The link came up: tell the C6 what is wanted (it may have rebooted, or still hold an earlier image's network).
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
pub fn link_up(s: &mut Session) {
    if !s.wifi_on() {
        kprintln!("c6 wifi: no channel (older c6 image)");
        return;
    }
    if WISH_SET.swap(1, Relaxed) == 0 {
        policy().want(matches!(wanted(), Request::Join(_)));
    }
    let act = policy().link_up();
    apply(s, act);
}

/// Every serve pass: a radio that could not start is asked again when its backoff is over.
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
pub fn tick(s: &mut Session, now_ms: u32) {
    let act = policy().tick(now_ms);
    apply(s, act);
}

/// The link went down: the station's state is unknown until the next report.
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
pub fn link_down() {
    policy().link_down();
    STATE.store(StaState::Off as u8, Relaxed);
    RSSI.store(0, Relaxed);
}

/// A STATUS from the C6.
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
pub fn status(s: &mut Session, st: Status, now_ms: u32) {
    STATE.store(st.state as u8, Relaxed);
    #[cfg(feature = "c6-mgr")]
    for (a, b) in MAC.iter().zip(st.mac) {
        a.store(b, Relaxed);
    }
    RSSI.store(st.rssi, Relaxed);
    let name = match st.state {
        StaState::Off => "off",
        StaState::Joining => "joining",
        StaState::Up => "up",
        StaState::Retry => "retry",
        StaState::Fault => "fault",
    };
    kprintln!(
        "c6 wifi: {name} ch={} rssi={} joins={} fails={} reason={}",
        st.channel,
        st.rssi,
        st.joins,
        st.fails,
        st.reason
    );
    let sta = match st.state {
        StaState::Off => wp::Sta::Off,
        StaState::Joining => wp::Sta::Joining,
        StaState::Up => wp::Sta::Up,
        StaState::Retry => wp::Sta::Retry,
        StaState::Fault => wp::Sta::Fault,
    };
    let before = policy().halted();
    let act = policy().status(sta, st.reason, st.fails, now_ms);
    if policy().halted() != before {
        kprintln!(
            "c6 wifi: giving up: the passphrase or security mode keeps failing (kind={}); `wifi join` tries again",
            wp::FailKind::Auth.name()
        );
    }
    apply(s, act);
}

/// NET_STATUS's answer: no IP stack yet (#770 increment 3), so `has_ip` is false.
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
pub fn net() -> Net {
    let wifi = match StaState::from_u8(STATE.load(Relaxed)) {
        Some(StaState::Up) => WifiState::Connected,
        Some(StaState::Joining | StaState::Retry) => WifiState::Connecting,
        _ => WifiState::Off,
    };
    let rssi = if wifi == WifiState::Connected { RSSI.load(Relaxed) } else { 0 };
    Net { wifi, rssi, has_ip: false }
}

/// Whether the station is associated (the Ethernet channel carries frames only then).
#[cfg(feature = "c6-mgr")]
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
pub fn station_up() -> bool {
    STATE.load(Relaxed) == StaState::Up as u8
}

/// The station's MAC as last reported (zero before any report).
#[cfg(feature = "c6-mgr")]
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
pub fn station_mac() -> [u8; 6] {
    let mut m = [0u8; 6];
    for (d, a) in m.iter_mut().zip(MAC.iter()) {
        *d = a.load(Relaxed);
    }
    m
}

/// The Wi-Fi bench words (#871): `wifi scan|list|status|join|leave`. Never takes or prints a secret; the lists carry the
/// neighbours' SSIDs and BSSIDs on purpose, for the person at the bench.
#[cfg(all(feature = "sys-dev", feature = "c6-mgr"))]
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
pub fn word(line: &str) {
    use crate::kreplyln;
    use lichen_kcore::wificmd::{self, Wifi};
    let cmd = match wificmd::parse(line) {
        Ok(c) => c,
        Err(reason) => return kreplyln!("wifi err reason={reason}"),
    };
    let Some(()) = super::super::prodlink::with_session(|s| run(s, cmd)) else {
        return kreplyln!("wifi err reason=no_link");
    };
    fn run(s: &mut Session, cmd: Wifi) {
        match cmd {
            Wifi::Scan => match s.request_scan() {
                Ok(()) => kreplyln!("wifi scan asked"),
                Err(_) => kreplyln!("wifi err reason=busy"),
            },
            Wifi::List => {
                kreplyln!("wifi list n={}", s.scan().len());
                for (i, e) in s.scan().iter().enumerate() {
                    let b = e.bssid;
                    kreplyln!(
                        "wifi ap i={i} ssid={} bssid={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} ch={} rssi={} auth={:?}",
                        core::str::from_utf8(e.ssid()).unwrap_or("<binary>"),
                        b[0],
                        b[1],
                        b[2],
                        b[3],
                        b[4],
                        b[5],
                        e.channel,
                        e.rssi,
                        e.auth
                    );
                }
            }
            Wifi::Status => {
                let st = STATE.load(Relaxed);
                kreplyln!(
                    "wifi status state={} rssi={} kind={} halted={}",
                    st,
                    RSSI.load(Relaxed),
                    policy().last_failure().name(),
                    policy().halted().is_some()
                );
            }
            Wifi::Join => {
                let act = policy().want(matches!(wanted(), Request::Join(_)));
                apply(s, act);
                kreplyln!("wifi join sent={}", act == Act::Join);
            }
            Wifi::Leave => {
                let act = policy().want(false);
                apply(s, act);
                kreplyln!("wifi leave sent");
            }
        }
    }
}
