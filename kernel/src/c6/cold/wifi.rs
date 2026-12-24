//! The P4's side of the C6 Wi-Fi station (#770): what the kernel wants of it at every link-up, and what it last
//! reported (NET_STATUS). The wifi-bench image wants the bench network from LICHEN_WIFI_FILE; every other image wants
//! none and says so (LEAVE), so a C6 left joined by an earlier image goes quiet.
//!
//! The owner's switches (#952, `cold::radios`) block the policy: a blocked station is told to leave, joins nothing and is
//! not asked to scan; the wish and the saved list stay, and unblocking rejoins.
//!
//! No SSID, passphrase, BSSID or MAC is ever printed (bench logs are quoted in public issues): the state, channel, RSSI,
//! counters and the driver's reason code only.
use crate::c6::cold::radios;
use crate::global::Global;
use crate::kprintln;
use core::sync::atomic::{AtomicI8, AtomicU8, Ordering::Relaxed};
use lichen_abi::svc::system::{
    Net, ScanState, WifiAuth, WifiFail, WifiSta, WifiState, WifiStatus, WIFI_PSK_MAX, WIFI_SSID_MAX,
};
use lichen_abi::{err, wipe, Errno};
use lichen_kcore::systemsvc::ApRow;
use lichen_kcore::wifipolicy::{self as wp, Act, Policy, Want};
use lichen_kcore::wifistore::{self, DeviceKey, WifiStore};
use lichen_link::wifi::{Auth, Creds, Request, ScanStatus, StaState, Status};
use lichen_link_host::Session;

#[cfg(feature = "wifi-bench")]
mod creds {
    // NET, written by build.rs from LICHEN_WIFI_FILE (empty in every other image, and then not compiled in).
    include!(concat!(env!("OUT_DIR"), "/wifi-creds.rs"));
}

/// The bench image's own network: a mark, the two lengths, the name and the passphrase. `tools/wifi_image.py` finds it in the finished
/// image and fills in another one.
#[cfg(feature = "wifi-bench")]
#[used]
static BENCH_NET: [u8; creds::NET.len()] = creds::NET;

#[cfg(feature = "wifi-bench")]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn bench_net() -> Option<Creds> {
    // SAFETY: a static of this image. Volatile, because the bytes in flash may differ from the ones that were compiled.
    let b = unsafe { core::ptr::read_volatile(&raw const BENCH_NET) };
    let (&[ssid_len, psk_len], fields) = b.get(16..)?.split_first_chunk::<2>()?;
    let (ssid, psk) = fields.split_at_checked(WIFI_SSID_MAX)?;
    Creds::new(ssid.get(..usize::from(ssid_len))?, psk.get(..usize::from(psk_len))?)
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

/// The network a person asked for through the system service (#863): kept in kernel RAM for the session because the
/// JOIN is sent again at every link-up (a rebooted C6 knows nothing). Plain arrays, wiped on leave; nothing here is ever
/// printed.
struct Wish {
    ssid: [u8; WIFI_SSID_MAX],
    ssid_len: u8,
    psk: [u8; WIFI_PSK_MAX],
    psk_len: u8,
    set: bool,
    /// The saved list holds this network (it came from there, or was written after its first successful join).
    persisted: bool,
}

impl Wish {
    const fn none() -> Self {
        Wish { ssid: [0; WIFI_SSID_MAX], ssid_len: 0, psk: [0; WIFI_PSK_MAX], psk_len: 0, set: false, persisted: false }
    }

    fn set(&mut self, c: &Creds) {
        self.wipe();
        for (d, b) in self.ssid.iter_mut().zip(c.ssid()) {
            *d = *b;
        }
        for (d, b) in self.psk.iter_mut().zip(c.psk()) {
            *d = *b;
        }
        self.ssid_len = c.ssid().len() as u8;
        self.psk_len = c.psk().len() as u8;
        self.set = true;
        self.persisted = false;
    }

    fn creds(&self) -> Option<Creds> {
        if !self.set {
            return None;
        }
        Creds::new(self.ssid.get(..usize::from(self.ssid_len))?, self.psk.get(..usize::from(self.psk_len))?)
    }

    fn wipe(&mut self) {
        wipe(&mut self.ssid);
        wipe(&mut self.psk);
        *self = Wish::none();
    }
}

static WISH: Global<Wish> = Global::new(Wish::none());

fn wish() -> &'static mut Wish {
    // SAFETY: core 0's serve loop only (the system service's cold entry and prodlink's cold step, one at a time), and
    // no caller holds the borrow across another call into this module.
    unsafe { WISH.get() }
}

/// The scan's state for WIFI_STATUS (`ScanState` as u8) and the associated channel (0 unless up).
static SCAN: AtomicU8 = AtomicU8::new(ScanState::Idle as u8);
static CHANNEL: AtomicU8 = AtomicU8::new(0);

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn wanted() -> Request {
    if let Some(c) = wish().creds() {
        return Request::Join(c);
    }
    #[cfg(feature = "wifi-bench")]
    if let Some(c) = bench_net() {
        return Request::Join(c);
    }
    Request::Leave
}

/// What the policy is told of `wanted`: a saved network has joined before.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn want() -> Want {
    match wanted() {
        Request::Join(_) if wish().persisted => Want::Known,
        Request::Join(_) => Want::New,
        _ => Want::Nothing,
    }
}

/// The P4's policy (#871): the wish, the resend at link-up, what follows repeated auth failures.
static POLICY: Global<Policy> = Global::new(Policy::new());
static WISH_SET: AtomicU8 = AtomicU8::new(0);

fn policy() -> &'static mut Policy {
    // SAFETY: core 0's serve loop only (prodlink's cold step and the console's cold command, one at a time).
    unsafe { POLICY.get() }
}

/// What the policy decided, sent to the C6.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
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

/// Tells the policy what the owner's switches say now (#952).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn obey() -> Act {
    policy().block(!radios::get().wifi())
}

/// Before the session is polled: the LEAVE takes the place of a JOIN still waiting there, which then never leaves, and
/// whatever else waits there to be transmitted is dropped.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn before_poll(s: &mut Session) {
    let act = obey();
    apply(s, act);
    if !radios::get().wifi() {
        s.drop_scan();
        #[cfg(feature = "c6-mgr")]
        s.drop_net_tx();
        // a scan the C6 already runs ends unheard: the page must not show its networks as if the radio were on
        SCAN.store(ScanState::Idle as u8, Relaxed);
    }
}

/// The radio switched off refuses in the words of a radio that is not there.
fn allowed() -> Result<(), Errno> {
    if radios::get().wifi() {
        Ok(())
    } else {
        Err(err::ENODEV)
    }
}

/// The one place a scan is asked: ENODEV switched off (or no link), EBUSY while the last ask has not left.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn ask_scan(s: &mut Session) -> Result<(), Errno> {
    allowed()?;
    s.request_scan().map_err(|_| err::EBUSY)
}

/// The link came up: tell the C6 what is wanted (it may have rebooted, or still hold an earlier image's network).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn link_up(s: &mut Session) {
    if !s.wifi_on() {
        kprintln!("c6 wifi: no channel (older c6 image)");
        return;
    }
    if WISH_SET.swap(1, Relaxed) == 0 {
        // a reboot: the network joined last time comes back from the sealed list, with no one at the badge (#863)
        restore();
        policy().want(want());
    }
    // the link is not up for the policy yet: this only records the switch, `link_up` says it
    obey();
    let act = policy().link_up();
    apply(s, act);
}

/// Every serve pass: a radio that could not start is asked again when its backoff is over.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn tick(s: &mut Session, now_ms: u32) {
    let act = policy().tick(now_ms);
    apply(s, act);
    // an "up" that stands counts some seconds after a join, with no status to say so (#965)
    if policy().joined() {
        persist_first_join();
    }
}

/// The link went down: the station's state is unknown until the next report.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn link_down() {
    policy().link_down();
    STATE.store(StaState::Off as u8, Relaxed);
    RSSI.store(0, Relaxed);
    CHANNEL.store(0, Relaxed);
    // a scan asked on the lost link will not be answered
    SCAN.store(ScanState::Idle as u8, Relaxed);
}

/// A STATUS from the C6.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn status(s: &mut Session, st: Status, now_ms: u32) {
    STATE.store(st.state as u8, Relaxed);
    #[cfg(feature = "c6-mgr")]
    for (a, b) in MAC.iter().zip(st.mac) {
        a.store(b, Relaxed);
    }
    RSSI.store(st.rssi, Relaxed);
    CHANNEL.store(st.channel, Relaxed);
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
    let before = (policy().halted(), policy().auth_waiting());
    let act = policy().status(sta, st.reason, st.fails, now_ms);
    if st.state == StaState::Up && policy().joined() {
        persist_first_join();
    }
    if policy().auth_waiting() && !before.1 {
        kprintln!(
            "c6 wifi: the passphrase of a known network keeps failing; next try in {} s",
            wp::AUTH_WAIT_MS / 1000
        );
    }
    if policy().halted() != before.0 {
        kprintln!(
            "c6 wifi: giving up: the passphrase or security mode keeps failing (kind={}); `wifi join` tries again",
            wp::FailKind::Auth.name()
        );
    }
    apply(s, act);
}

/// NET_STATUS's answer: the radio's state. `has_ip` is reserved and always false: the IP stack is the net service's (a U-mode
/// process), the kernel never sees an address, and its consumers ask the net service (`svc::net` INFO).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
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
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn station_up() -> bool {
    STATE.load(Relaxed) == StaState::Up as u8 && radios::get().wifi()
}

/// The station's MAC as last reported (zero before any report).
#[cfg(feature = "c6-mgr")]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn station_mac() -> [u8; 6] {
    let mut m = [0u8; 6];
    for (d, a) in m.iter_mut().zip(MAC.iter()) {
        *d = a.load(Relaxed);
    }
    m
}

/// The Wi-Fi bench words (#871): `wifi scan|list|status|join|leave`. Never takes or prints a secret; the lists carry the
/// neighbours' SSIDs and BSSIDs on purpose, for the person at the bench.
#[cfg(feature = "dev-wifi")]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
#[inline(never)] // check.sh looks for its name: present in sys-dev-net, absent in sys-dev-prod (#909, #959)
pub fn word(line: &str) {
    use crate::kreplyln;
    use lichen_kcore::wificmd::{self, Wifi};
    let cmd = match wificmd::parse(line) {
        Ok(c) => c,
        Err(reason) => return kreplyln!("err reason={reason}"),
    };
    let Some(done) = super::super::prodlink::with_session(|s| run(s, cmd)) else {
        return kreplyln!("err reason=no_link");
    };
    // every reply ends with one terminator (`ok` or `err reason=`): lichen-bench's `--send` waits for it before the next word
    if done {
        kreplyln!("ok");
    }
    /// False when the word already ended its reply with an `err`.
    fn run(s: &mut Session, cmd: Wifi) -> bool {
        match cmd {
            Wifi::Scan => match ask_scan(s) {
                Ok(()) => kreplyln!("wifi scan asked"),
                Err(e) => {
                    kreplyln!("err reason={}", if e == err::ENODEV { "radio_off" } else { "busy" });
                    return false;
                }
            },
            Wifi::List => {
                kreplyln!("wifi list n={}", s.scan().len());
                for (i, e) in s.scan().iter().enumerate() {
                    let b = e.bssid;
                    kreplyln!(
                        "wifi ap i={i} ssid={} bssid={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} ch={} rssi={} auth={:?}",
                        lichen_kcore::logsafe::quoted(e.ssid()).as_str(),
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
                let act = policy().want(want());
                apply(s, act);
                kreplyln!("wifi join sent={}", act == Act::Join);
            }
            Wifi::Net => {
                let st = s.stats();
                kreplyln!("wifi net rx={} tx={} dropped={} bad={}", st.net_rx, st.net_tx, st.net_dropped, st.net_bad);
                match super::netlink::drops() {
                    Some((rx, tx)) => kreplyln!("wifi net queue rx_dropped={rx} tx_dropped={tx}"),
                    None => kreplyln!("wifi net queue none"),
                }
            }
            Wifi::Leave => {
                let act = policy().want(Want::Nothing);
                apply(s, act);
                kreplyln!("wifi leave sent");
            }
        }
        true
    }
}

/// A scan finished or was refused (`HostEvent::WifiScan`).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn scan_done(st: ScanStatus) {
    if !radios::get().wifi() {
        return;
    }
    let s = match st {
        ScanStatus::Done => ScanState::Done,
        ScanStatus::Busy => ScanState::Busy,
        ScanStatus::Fault => ScanState::Fault,
    };
    SCAN.store(s as u8, Relaxed);
}

/// The system service's WIFI_SCAN: ask the C6 for a scan. ENODEV without a link to a C6 that speaks Wi-Fi, EBUSY while the
/// previous ask has not left.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn scan() -> Result<(), Errno> {
    super::super::prodlink::with_session(|s| {
        if !s.is_up() || !s.wifi_on() {
            return Err(err::ENODEV);
        }
        ask_scan(s)?;
        SCAN.store(ScanState::Scanning as u8, Relaxed);
        Ok(())
    })
    .unwrap_or(Err(err::ENODEV))
}

/// WIFI_AP: network `index` of the last scan, its SSID into `ssid`. `None` past the end, and while a scan runs (its list
/// is being replaced).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn ap(index: u8, ssid: &mut [u8; WIFI_SSID_MAX]) -> Result<Option<ApRow>, Errno> {
    if SCAN.load(Relaxed) != ScanState::Done as u8 {
        return Ok(None);
    }
    let row = super::super::prodlink::with_session(|s| {
        let e = s.scan().iter().nth(usize::from(index))?;
        for (d, b) in ssid.iter_mut().zip(e.ssid()) {
            *d = *b;
        }
        Some(ApRow { ssid_len: e.ssid().len() as u8, rssi: e.rssi, channel: e.channel, auth: wire_auth(e.auth) })
    });
    Ok(row.flatten())
}

fn wire_auth(a: Auth) -> WifiAuth {
    match a {
        Auth::Open => WifiAuth::Open,
        Auth::Wep => WifiAuth::Wep,
        Auth::Wpa => WifiAuth::Wpa,
        Auth::Wpa2 => WifiAuth::Wpa2,
        Auth::Wpa3 => WifiAuth::Wpa3,
        Auth::Wpa2Wpa3 => WifiAuth::Wpa2Wpa3,
        Auth::Enterprise => WifiAuth::Enterprise,
        Auth::Other => WifiAuth::Other,
    }
}

/// WIFI_JOIN: want this network from now on. The credentials stay in `WISH` until `leave`; the JOIN goes out now when the
/// link is up, and at every later link-up.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn join(ssid: &[u8], psk: &[u8]) -> Result<(), Errno> {
    join_as(ssid, psk, false)
}

/// `saved`: the credentials come from the saved list.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn join_as(ssid: &[u8], psk: &[u8], saved: bool) -> Result<(), Errno> {
    allowed()?;
    let c = Creds::new(ssid, psk).ok_or(err::EINVAL)?;
    if wish().creds().as_ref() != Some(&c) {
        policy().switched();
    }
    wish().set(&c);
    wish().persisted = saved;
    WISH_SET.store(1, Relaxed);
    let act = policy().want(want());
    let _ = super::super::prodlink::with_session(|s| apply(s, act));
    Ok(())
}

/// WIFI_LEAVE: drop the wish, wipe the credentials and tell the C6.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn leave() -> Result<(), Errno> {
    wish().wipe();
    // Disconnect: the network stays saved but is no longer joined by itself at the next boot
    saved::deactivate();
    WISH_SET.store(1, Relaxed);
    let act = policy().want(Want::Nothing);
    let _ = super::super::prodlink::with_session(|s| apply(s, act));
    Ok(())
}

/// WIFI_STATUS: state and numbers only.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn report() -> WifiStatus {
    let up = STATE.load(Relaxed) == StaState::Up as u8;
    let sta = match StaState::from_u8(STATE.load(Relaxed)) {
        Some(StaState::Joining) => WifiSta::Joining,
        Some(StaState::Up) => WifiSta::Up,
        Some(StaState::Retry) => WifiSta::Retry,
        Some(StaState::Fault) => WifiSta::Fault,
        // off between two rounds of tries: to a person that is a retry, not a radio to wait for
        _ if policy().auth_waiting() => WifiSta::Retry,
        _ => WifiSta::Off,
    };
    let fail = match policy().last_failure() {
        wp::FailKind::None => WifiFail::None,
        wp::FailKind::Auth => WifiFail::Auth,
        wp::FailKind::NoAp => WifiFail::NoAp,
        wp::FailKind::Lost => WifiFail::Lost,
        wp::FailKind::Other => WifiFail::Other,
    };
    let scan = match SCAN.load(Relaxed) {
        1 => ScanState::Scanning,
        2 => ScanState::Done,
        3 => ScanState::Busy,
        4 => ScanState::Fault,
        _ => ScanState::Idle,
    };
    let count = super::super::prodlink::with_session(|s| s.scan().len()).unwrap_or(0);
    WifiStatus {
        sta,
        fail,
        halted: policy().halted().is_some(),
        wanted: wish().set,
        rssi: if up { RSSI.load(Relaxed) } else { 0 },
        channel: if up { CHANNEL.load(Relaxed) } else { 0 },
        scan,
        scan_count: if scan == ScanState::Done { count.min(255) as u8 } else { 0 },
    }
}

/// The saved networks (#863): the sealed list in sysdata (`kcore::wifistore`). Cold code, core 0 only. Nothing here prints a
/// name or a passphrase: the log lines say what happened, never to what.
mod saved {
    use super::*;
    use crate::placeflash::{PlaceFlash, SCRATCH};
    use lichen_kcore::sysdata;
    use lichen_kcore::wifistore::Error as StoreError;

    /// Runs `f` on the store with the device key. `make`: create the key when there is none (a save); otherwise a missing
    /// key means an empty list (`Ok(None)`). A list that does not open is replaced by an empty one under a new key.
    fn with_store<T>(
        make: bool,
        mut f: impl FnMut(&mut WifiStore<'_, PlaceFlash>, &DeviceKey) -> Result<T, StoreError>,
    ) -> Result<Option<T>, StoreError> {
        let mut key_flash = PlaceFlash(sysdata::WIFI_KEY);
        let key = match wifistore::load_key(&mut key_flash) {
            Ok(k) => k,
            Err(StoreError::NoKey) if make => new_key(&mut key_flash)?,
            Err(StoreError::NoKey) => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut nets = PlaceFlash(sysdata::WIFI_NETS);
        // SAFETY: core 0's serve loop only, one operation at a time; the borrow ends with this call.
        let scratch = unsafe { SCRATCH.get() };
        let mut store = WifiStore::new(&mut nets, scratch);
        match f(&mut store, &key) {
            Err(StoreError::Corrupt) if make => {
                // the sealed list is lost (a flipped bit, a key from before): start over under a new key
                kprintln!("c6 wifi: saved networks lost, starting a new list");
                store.erase_all()?;
                drop(store);
                let key = new_key(&mut key_flash)?;
                let mut store = WifiStore::new(&mut nets, scratch);
                f(&mut store, &key).map(Some)
            }
            r => r.map(Some),
        }
    }

    fn new_key(f: &mut PlaceFlash) -> Result<DeviceKey, StoreError> {
        wifistore::make_key(f, &mut crate::prod::key_material)
    }

    fn errno(e: StoreError) -> Errno {
        match e {
            StoreError::Full => err::ENOSPC,
            StoreError::BadCreds => err::EINVAL,
            _ => err::EIO,
        }
    }

    pub fn name(index: u8, ssid: &mut [u8; WIFI_SSID_MAX]) -> Result<Option<(u8, bool)>, Errno> {
        let r = with_store(false, |s, k| s.name(k, usize::from(index), ssid)).map_err(errno)?;
        Ok(r.flatten().map(|n| (n.ssid_len, n.active)))
    }

    /// The saved passphrase of `ssid` into `psk` (the network becomes the active one): its length, `None` if not saved.
    pub fn select(ssid: &[u8], psk: &mut [u8; WIFI_PSK_MAX]) -> Result<Option<usize>, Errno> {
        Ok(with_store(false, |s, k| s.select(k, ssid, psk)).map_err(errno)?.flatten())
    }

    pub fn forget(ssid: &[u8]) -> Result<bool, Errno> {
        Ok(with_store(false, |s, k| s.forget(k, ssid)).map_err(errno)?.unwrap_or(false))
    }

    pub fn deactivate() {
        if with_store(false, |s, k| s.deactivate(k)).is_err() {
            kprintln!("c6 wifi: could not clear the saved network's auto-join");
        }
    }

    pub fn save(ssid: &[u8], psk: &[u8]) -> Result<(), StoreError> {
        with_store(true, |s, k| s.save(k, ssid, psk)).map(|_| ())
    }

    /// The active network into the buffers: `(ssid length, psk length)`.
    pub fn active(ssid: &mut [u8; WIFI_SSID_MAX], psk: &mut [u8; WIFI_PSK_MAX]) -> Option<(usize, usize)> {
        with_store(false, |s, k| s.active(k, ssid, psk)).ok().flatten().flatten()
    }
}

/// A reboot: join the network that was active when the badge went down, from the sealed list.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn restore() {
    if wish().set {
        return;
    }
    let (mut ssid, mut psk) = ([0u8; WIFI_SSID_MAX], [0u8; WIFI_PSK_MAX]);
    if let Some((sl, pl)) = saved::active(&mut ssid, &mut psk)
        && let Some(c) = Creds::new(&ssid[..sl], &psk[..pl])
    {
        wish().set(&c);
        wish().persisted = true;
    }
    wipe(&mut ssid);
    wipe(&mut psk);
}

/// The first time a typed network is up, it is saved: a join that never worked is not remembered.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn persist_first_join() {
    let w = wish();
    if !w.set || w.persisted {
        return;
    }
    w.persisted = true; // one try per join: a full list or a dead flash is not hammered at every status
    let r = saved::save(&w.ssid[..usize::from(w.ssid_len)], &w.psk[..usize::from(w.psk_len)]);
    match r {
        Ok(()) => kprintln!("c6 wifi: network saved"),
        Err(e) => kprintln!("c6 wifi: network not saved ({})", e.name()),
    }
}

/// WIFI_SAVED: network `index` of the saved list.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn saved_name(index: u8, ssid: &mut [u8; WIFI_SSID_MAX]) -> Result<Option<(u8, bool)>, Errno> {
    saved::name(index, ssid)
}

/// WIFI_FORGET: delete the saved network; leave it too when it is the one wanted.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn forget(ssid: &[u8]) -> Result<(), Errno> {
    if !saved::forget(ssid)? {
        return Err(err::ENOENT);
    }
    let w = wish();
    if w.set && &w.ssid[..usize::from(w.ssid_len)] == ssid {
        return leave();
    }
    Ok(())
}

/// WIFI_JOIN_SAVED: join the saved network with the passphrase kept in the sealed list.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn join_saved(ssid: &[u8]) -> Result<(), Errno> {
    // before `select`: a refused join must not make another network the one joined at boot
    allowed()?;
    let mut psk = [0u8; WIFI_PSK_MAX];
    let r = match saved::select(ssid, &mut psk)? {
        None => Err(err::ENOENT),
        Some(n) => join_as(ssid, &psk[..n], true),
    };
    wipe(&mut psk);
    r
}
