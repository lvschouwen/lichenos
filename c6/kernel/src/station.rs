//! The Wi-Fi station on the radio thread (#770, #637): carries out `lichen_c6_sdio::station`'s steps with esp-radio and
//! reports back. The P4 asks over the link's Wi-Fi channel (JOIN, LEAVE, STATUS_REQ); nothing here starts the radio
//! before a JOIN, and LEAVE or a QUIESCE drops the controller, which stops and deinitialises Wi-Fi.
//!
//! What goes on air while joined: probe requests for the wanted SSID, authentication, association, the WPA2 4-way
//! handshake, null-data and power-save frames, and a deauthentication on LEAVE. No IP traffic: the C6 runs no IP stack.
//!
//! Every start applies #637's facts: power save NONE (esp-radio's default, applied by `WifiController::new`), the
//! country NL set and read back. While up with the screen off and the P4 quiet the radio sleeps between beacons (#991,
//! `lichen_c6_sdio::psave`). The UART shows no SSID, BSSID, passphrase or MAC (bench logs are quoted in a public
//! issue): channel, RSSI, counters and the driver's reason code only.
use crate::radio::{LINE, now_us, say};
use crate::{acks, backlight, sdio, threads};
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};
use esp_radio::wifi::sta::StationConfig;
use esp_radio::wifi::{
    AuthenticationMethodConfig, Config, ConnectionError, ControllerConfig, DisconnectReason, Password, Ssid,
    WifiController,
};
use lichen_c6_sdio::attempt::{self, JOIN_LIMIT_MS, LEAVE_LIMIT_MS, SCAN_CHANNEL_MS, SCAN_LIMIT_MS, Stop};
use lichen_c6_sdio::engine::Backlight;
use lichen_c6_sdio::pace::Pace;
use lichen_c6_sdio::psave::{Mode, PowerSave};
use lichen_c6_sdio::scanlist::Strongest;
use lichen_c6_sdio::station::{Do, Station};
use lichen_link::wifi::{Auth, Creds, ScanEntry, StaState, Status};

/// While up, wait this long for a disconnect before looking at the link channel again.
const WATCH_MS: u32 = 200;
/// While up, read the RSSI this often (a move of 6 dB or more is reported).
const RSSI_EVERY_MS: u32 = 5_000;
/// Idle (off, or waiting out a backoff): look for a request this often.
const IDLE_MS: u32 = 50;
/// Bluetooth shares the antenna and the driver then has rules of its own for power save: that build changes nothing (#991).
const MAY_SLEEP: bool = !cfg!(feature = "ble");

/// The radio's sleep for the heartbeat's line: the state and the changes since the C6 booted.
static PS_NAME: AtomicU32 = AtomicU32::new(0);
static PS_CHANGES: AtomicU32 = AtomicU32::new(0);
const PS_NAMES: [&str; 3] = ["awake", "sleep", "refused"];

/// What the heartbeat prints (#991).
pub fn power_save() -> (&'static str, u32) {
    let name = PS_NAMES.get(PS_NAME.load(Relaxed) as usize).copied().unwrap_or("?");
    (name, PS_CHANGES.load(Relaxed))
}

fn note_power_save(ps: &PowerSave) {
    let at = PS_NAMES.iter().position(|n| *n == ps.name()).unwrap_or(0);
    PS_NAME.store(at as u32, Relaxed);
    PS_CHANGES.store(ps.changes(), Relaxed);
}

/// Frames that wait in the driver for the P4, and frames on their way to the air (#986). Each holds 1.7 to 1.85 KB of the radio
/// heap, and esp-radio's 32 of each would need more than the 78 KB that are free when joined. These are two connections' windows
/// in, and one pass of `net_pump` out: what finds no room waits in the link's queue, whose credits hold the P4 back.
const RX_QUEUE: usize = 24;
const TX_QUEUE: usize = 8;

fn ms() -> u32 {
    (now_us() / 1000) as u32
}

/// Polls `f` every 10 ms (asleep in between) until it is done, a LEAVE waits (`leave_waits`) or `limit_ms` is over. A future
/// given up is dropped; its driver call goes on until the caller drops the controller ([`leave`]).
fn within<F: core::future::Future>(f: F, limit_ms: u32, leave_waits: fn() -> bool) -> Result<F::Output, Stop> {
    let began = ms();
    let mut f = core::pin::pin!(f);
    let mut cx = core::task::Context::from_waker(core::task::Waker::noop());
    loop {
        if let core::task::Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return Ok(v);
        }
        if let Some(why) = attempt::stop(began, ms(), limit_ms, leave_waits()) {
            return Err(why);
        }
        // Bluetooth goes on, and can end, while Wi-Fi waits; it never starts then (#873)
        #[cfg(feature = "ble")]
        crate::ble::step(false);
        threads::sleep_ms(10);
    }
}

/// The radio thread's loop in every build without `radio-scan`.
pub fn run() -> ! {
    say(format_args!("c6 wifi: off until the P4 asks (JOIN on the link's Wi-Fi channel)"));
    // `tx-fixed-20`: the bench build for the first join row, TX power held at 20 dBm
    let mut st = if cfg!(feature = "tx-fixed-20") { Station::new().with_fixed_tx() } else { Station::new() };
    let mut ctl: Option<WifiController<'static>> = None;
    let mut rssi_at = 0u32;
    // the station's data path while it is up (#870); dropped with the association
    let mut ifc: Option<esp_radio::wifi::Interface> = None;
    let mut pace = Pace::new();
    loop {
        if st.state() != StaState::Up {
            ifc = None;
        }
        #[cfg(feature = "ble")]
        crate::ble::step(true);
        while let Some(r) = sdio::wifi_take() {
            st.request(r, ms());
        }
        if sdio::scan_take() {
            scan(&mut st, &mut ctl);
            publish(&mut st);
            // what the host said during the scan comes before the next join
            continue;
        }
        match st.next(ms()) {
            Do::Join(c) => join(&mut st, &mut ctl, &c),
            Do::Leave => {
                leave(&mut ctl);
                st.left(ms());
                // a stopped radio does not sleep
                st.ps().started();
                note_power_save(st.ps());
            }
            Do::Idle => match ctl.as_mut() {
                Some(c) if st.state() == StaState::Up => {
                    if ifc.is_none() {
                        ifc = esp_radio::wifi::Interface::try_station();
                    }
                    watch(&mut st, c, &mut ifc, &mut pace);
                    if acks::more_power() {
                        st.tx_unheard(ms());
                    }
                    if ms().wrapping_sub(rssi_at) >= RSSI_EVERY_MS {
                        rssi_at = ms();
                        if let Ok(r) = c.rssi() {
                            let r = r.clamp(-128, 127) as i8;
                            st.set_rssi(r);
                            st.tx_tick(r, ms());
                        }
                    }
                    if st.state() == StaState::Up && st.take_tx_change() {
                        apply_tx_power(st.tx().level());
                    }
                }
                #[cfg(feature = "ble")]
                _ if crate::ble::is_on() => threads::sleep_ms(10),
                _ => threads::sleep_ms(IDLE_MS),
            },
        }
        publish(&mut st);
    }
}

/// A scan the host asked for (#871): the radio is started if it is not (a scan transmits probe requests, so it is only done on
/// the host's word), the networks heard are sent strongest first, and a radio that nothing else wanted is stopped again.
fn scan(st: &mut Station, ctl: &mut Option<WifiController<'static>>) {
    use esp_hal::time::Duration;
    use esp_radio::wifi::scan::{ScanConfig, ScanTypeConfig};
    let started_here = ctl.is_none();
    if started_here {
        match start(st.tx().level()) {
            Some((w, mac)) => {
                *ctl = Some(w);
                st.set_mac(mac);
                st.ps().started();
                note_power_save(st.ps());
            }
            None => return sdio::scan_fault(),
        }
    }
    let Some(w) = ctl.as_mut() else { return sdio::scan_fault() };
    // no minimum: the driver stays the whole time on every channel, whether somebody has answered yet or not
    let listen = ScanTypeConfig::Active { min: Duration::ZERO, max: Duration::from_millis(SCAN_CHANNEL_MS.into()) };
    let cfg = ScanConfig::default().with_scan_type(listen).with_max(lichen_link::wifi::SCAN_MAX_APS);
    let found = match within(w.scan_async(&cfg), SCAN_LIMIT_MS, sdio::leave_waits) {
        Ok(found) => found,
        Err(why) => {
            say(format_args!("c6 wifi: scan given up ({why:?})"));
            // the driver may still be scanning: stop it whole. A network still wanted is joined again after the pause
            leave(ctl);
            if !started_here {
                st.left(ms());
            }
            return sdio::scan_fault();
        }
    };
    match found {
        Ok(aps) => {
            let list: alloc::vec::Vec<ScanEntry> = Strongest::of(aps.iter().map(|a| a.signal_strength))
                .indices()
                .filter_map(|i| {
                    let a = aps.get(i)?;
                    ScanEntry::new(
                        a.ssid.as_str().as_bytes(),
                        a.bssid,
                        a.channel,
                        a.signal_strength,
                        auth_of(a.auth_method),
                    )
                })
                .collect();
            say(format_args!("c6 wifi: scan found {}", list.len()));
            sdio::scan_put(&list);
        }
        Err(e) => {
            say(format_args!("c6 wifi: scan FAIL {e:?}"));
            sdio::scan_fault();
        }
    }
    // also when a network is wanted: a join starts the radio itself, and until then nothing asks for it
    if started_here {
        leave(ctl);
    }
}

fn auth_of(a: Option<esp_radio::wifi::AuthenticationMethod>) -> Auth {
    use esp_radio::wifi::AuthenticationMethod as M;
    match a {
        Some(M::None) => Auth::Open,
        Some(M::Wep) => Auth::Wep,
        Some(M::Wpa | M::WpaWpa2Personal) => Auth::Wpa,
        Some(M::Wpa2Personal) => Auth::Wpa2,
        Some(M::Wpa3Personal | M::Wpa3ExtPsk | M::Owe) => Auth::Wpa3,
        Some(M::Wpa2Wpa3Personal | M::Wpa3ExtPskMixed) => Auth::Wpa2Wpa3,
        Some(M::Wpa2Enterprise | M::Wpa3EntSuiteB192Bit) => Auth::Enterprise,
        _ => Auth::Other,
    }
}

fn publish(st: &mut Station) {
    if let Some(s) = st.take_status() {
        sdio::wifi_status(s);
        // the Ethernet channel follows the association (#870)
        sdio::net_up(s.state == StaState::Up);
        report(&s, st);
        // every join and leave re-creates driver tasks, queues and heap blocks: their high-water marks per change
        crate::radio::status();
    }
}

fn report(s: &Status, st: &Station) {
    say(format_args!(
        "c6 wifi: {} ch={} rssi={} joins={} fails={} reason={} tx={} up={} dn={} why={}",
        match s.state {
            StaState::Off => "off",
            StaState::Joining => "joining",
            StaState::Up => "up",
            StaState::Retry => "retry",
            StaState::Fault => "fault",
        },
        s.channel,
        s.rssi,
        s.joins,
        s.fails,
        s.reason,
        st.tx().level(),
        st.tx().ups(),
        st.tx().downs(),
        st.tx().why().name()
    ));
}

/// One association attempt, starting the controller first when it is not running.
fn join(st: &mut Station, ctl: &mut Option<WifiController<'static>>, c: &Creds) {
    st.joining(c);
    publish(st);
    if ctl.is_none() {
        match start(st.tx().level()) {
            Some((w, mac)) => {
                *ctl = Some(w);
                st.set_mac(mac);
                st.ps().started();
                note_power_save(st.ps());
            }
            None => {
                st.fault(ms());
                return;
            }
        }
    }
    let Some(cfg) = station_config(c) else {
        // the link's decoder admits only credentials esp-radio takes as well; a mismatch is a bug, not a retry
        say(format_args!("c6 wifi: credentials refused by the driver"));
        // a fault leaves nothing running: the station's `active` is cleared, so no later LEAVE would stop it
        leave(ctl);
        st.fault(ms());
        return;
    };
    let Some(w) = ctl.as_mut() else { return };
    if let Err(e) = w.set_config(&cfg) {
        say(format_args!("c6 wifi: config FAIL {e:?}"));
        // a failed set_config leaves the driver stopped: the next join must restart through start(), which sets the TX
        // power limit, country and power save and reads them back
        leave(ctl);
        st.failed(0, ms());
        return;
    }
    if !strongest_first() {
        say(format_args!("c6 wifi: the first access point heard is taken, not the strongest"));
    }
    // a join begins awake; the limit is checked below
    stay_awake(st);
    // after set_config: it may have restarted the driver, so the country and the limit are set and read back again
    if !set_country() {
        leave(ctl);
        st.failed(0, ms());
        return;
    }
    let want = st.tx().level();
    let tx = apply_tx_power(want);
    say(format_args!("c6 wifi: tx limit {want} (0.25 dBm), driver holds {tx}"));
    if tx != want {
        // fail closed: never transmit with a limit nobody set or read back (review-770 M4)
        say(format_args!("c6 wifi: tx limit not applied, join abandoned"));
        leave(ctl);
        st.failed(0, ms());
        return;
    }
    match within(w.connect_async(), JOIN_LIMIT_MS, sdio::leave_waits) {
        Ok(Ok(info)) => {
            let rssi = w.rssi().map_or(0, |r| r.clamp(-128, 127) as i8);
            acks::forget();
            st.joined(info.channel, rssi);
        }
        Ok(Err(ConnectionError::Failed(d))) => {
            let reason = reason_code(d.reason);
            // how well we heard the one that refused or did not answer: far away, or something else
            say(format_args!("c6 wifi: join failed, reason {reason}, heard at {} dBm", d.rssi));
            st.failed(reason, ms());
        }
        Ok(Err(e)) => {
            say(format_args!("c6 wifi: connect FAIL {e:?}"));
            st.failed(0, ms());
        }
        Err(why) => {
            say(format_args!("c6 wifi: join given up ({why:?})"));
            leave(ctl);
            match why {
                Stop::Unwanted => st.left(ms()),
                Stop::TimeUp => st.failed(0, ms()),
            }
        }
    }
}

fn station_config(c: &Creds) -> Option<Config> {
    let auth = if c.psk().is_empty() {
        AuthenticationMethodConfig::Open
    } else {
        AuthenticationMethodConfig::Wpa2Personal(Password::try_from(c.psk()).ok()?)
    };
    let ssid = Ssid::try_from(c.ssid()).ok()?;
    Some(Config::Station(StationConfig::default().with_ssid(ssid).with_authentication(auth)))
}

/// Bring Wi-Fi up as a station (no association yet): the controller, the country, the station's MAC.
fn start(level: i8) -> Option<(WifiController<'static>, [u8; 6])> {
    crate::tick::line_on(LINE);
    let t0 = now_us();
    // SAFETY: the WIFI peripheral's only user (kmain dropped esp_hal::init's Peripherals unused); a previous controller
    // was dropped before this one is made (`leave`).
    let wifi = unsafe { esp_hal::peripherals::WIFI::steal() };
    let config = ControllerConfig::default().with_rx_queue_size(RX_QUEUE).with_tx_queue_size(TX_QUEUE);
    let w = match WifiController::new(wifi, config) {
        Ok(w) => w,
        Err(e) => {
            say(format_args!("c6 wifi: init FAIL {e:?}"));
            return None;
        }
    };
    if !set_country() {
        return None;
    }
    let (ps, tx) = set_ps_none(level);
    if tx != level.min(lichen_c6_sdio::txpower::MAX_LEVEL) {
        say(format_args!("c6 wifi: tx limit {level} not applied (driver holds {tx}), not started"));
        return None;
    }
    say(format_args!(
        "c6 wifi: started in {} ms, ps {ps}, max tx {tx} (0.25 dBm), country NL 1-13",
        (now_us() - t0) / 1000
    ));
    Some((w, station_mac()))
}

/// #637: power save NONE after every start (the default modem sleep adds RTT spikes of hundreds of ms), read back; and
/// the TX power limit the driver holds, read back for the record (esp-radio sets it at start; unit 0.25 dBm).
fn set_ps_none(level: i8) -> (&'static str, i8) {
    use esp_wifi_sys_esp32c6::include::{
        esp_wifi_get_max_tx_power, esp_wifi_get_ps, esp_wifi_set_max_tx_power, esp_wifi_set_ps,
        wifi_ps_type_t_WIFI_PS_NONE,
    };
    let mut ps = u32::MAX;
    let mut tx = 0i8;
    // SAFETY: the driver is started (WifiController::new starts it); each call reads or writes one caller-owned value.
    let ok = unsafe {
        esp_wifi_set_ps(wifi_ps_type_t_WIFI_PS_NONE) == 0
            && esp_wifi_set_max_tx_power(level.min(lichen_c6_sdio::txpower::MAX_LEVEL)) == 0
            && esp_wifi_get_ps(&mut ps) == 0
            && esp_wifi_get_max_tx_power(&mut tx) == 0
    };
    let ps = match (ok, ps == wifi_ps_type_t_WIFI_PS_NONE) {
        (true, true) => "none",
        (true, false) => "NOT none (read back differs)",
        (false, _) => "FAIL",
    };
    (ps, tx)
}

/// The radio's sleep as the policy wants it, set and read back (#991). The TX power limit is written and read back again
/// after it, and a driver that then does not hold it counts as refusing. A refusal leaves the radio awake; until the driver
/// takes that too, the policy asks again.
fn set_power_save(st: &mut Station, mode: Mode) {
    let level = st.tx().level();
    if !(write_ps(mode) && apply_tx_power(level) == level) {
        let awake = write_ps(Mode::Awake);
        if st.ps().refused(awake, ms()) {
            let then = if awake { "awake until the next start" } else { "and awake too, asked again" };
            say(format_args!("c6 wifi: power save {mode:?} refused, {then}"));
        }
    }
    note_power_save(st.ps());
}

/// For a join, and when the link is lost: there are no beacons of a network to sleep between.
fn stay_awake(st: &mut Station) {
    if MAY_SLEEP {
        st.ps().join();
        set_power_save(st, Mode::Awake);
    }
}

/// False: the driver refused, or holds something else.
fn write_ps(mode: Mode) -> bool {
    use esp_wifi_sys_esp32c6::include::{
        esp_wifi_get_ps, esp_wifi_set_ps, wifi_ps_type_t_WIFI_PS_MIN_MODEM, wifi_ps_type_t_WIFI_PS_NONE,
    };
    let want = match mode {
        Mode::Awake => wifi_ps_type_t_WIFI_PS_NONE,
        Mode::Sleep => wifi_ps_type_t_WIFI_PS_MIN_MODEM,
    };
    let mut got = u32::MAX;
    // SAFETY: the driver is started (a controller exists); each call reads or writes one caller-owned value.
    let ok = unsafe { esp_wifi_set_ps(want) == 0 && esp_wifi_get_ps(&mut got) == 0 };
    ok && got == want
}

/// The ladder's level (#770, 0.25 dBm; never past the 20 dBm EU limit) written to the driver and read back: what the
/// driver holds is what the status line reports. A driver that refuses leaves the old limit (0 here reads as a failure).
fn apply_tx_power(level: i8) -> i8 {
    use esp_wifi_sys_esp32c6::include::{esp_wifi_get_max_tx_power, esp_wifi_set_max_tx_power};
    let mut got = 0i8;
    // SAFETY: the driver is started (a controller exists); each call reads or writes one caller-owned value.
    let ok = unsafe {
        esp_wifi_set_max_tx_power(level.min(lichen_c6_sdio::txpower::MAX_LEVEL)) == 0
            && esp_wifi_get_max_tx_power(&mut got) == 0
    };
    if ok { got } else { 0 }
}

/// Of several access points with the network's name the strongest is joined, and the next one when that does not answer
/// (#770). esp-radio asks the driver for the first one it hears, and its setting is unstable API: in a house with several that
/// was now and then the farthest, which our quiet start level does not reach. Each gets one try, not the library's two: they share
/// [`JOIN_LIMIT_MS`], and the next attempt comes anyway. False: the driver refused, and joins as before.
fn strongest_first() -> bool {
    use esp_wifi_sys_esp32c6::include::{
        esp_wifi_get_config, esp_wifi_set_config, wifi_config_t, wifi_interface_t_WIFI_IF_STA,
        wifi_scan_method_t_WIFI_ALL_CHANNEL_SCAN,
    };
    // SAFETY: a C union of structs of integers and byte arrays, of which all zeros is a value.
    let mut cfg: wifi_config_t = unsafe { core::mem::zeroed() };
    // SAFETY: the driver is started and holds a station's configuration, so `sta` is the union's live side; both calls take a
    // pointer to a caller-owned value and copy it.
    let ok = unsafe {
        esp_wifi_get_config(wifi_interface_t_WIFI_IF_STA, &mut cfg) == 0 && {
            cfg.sta.scan_method = wifi_scan_method_t_WIFI_ALL_CHANNEL_SCAN;
            cfg.sta.failure_retry_cnt = 0;
            esp_wifi_set_config(wifi_interface_t_WIFI_IF_STA, &mut cfg) == 0
        }
    };
    // SAFETY: as above; volatile, so that the passphrase in this copy does not stay behind. The library's own copies do.
    unsafe { core::ptr::write_volatile(&mut cfg, core::mem::zeroed()) };
    ok
}

/// The regulatory domain (#637: set NL explicitly at every start and read it back, not the default "01"/802.11d that
/// esp-radio applies in `WifiController::new` since 1.0.0-rc.0 ("CN" before); its setter is unstable API). False: the
/// driver does not hold it, and nothing may be transmitted (#638, `lichen_c6_sdio::country`).
fn set_country() -> bool {
    use esp_wifi_sys_esp32c6::include::{
        esp_wifi_get_country, esp_wifi_set_country, wifi_country_policy_t_WIFI_COUNTRY_POLICY_MANUAL, wifi_country_t,
    };
    use lichen_c6_sdio::country::{Country, NL, holds};
    let want = wifi_country_t {
        cc: [NL.code[0], NL.code[1], b' '],
        schan: NL.first,
        nchan: NL.channels,
        max_tx_power: 0,
        policy: wifi_country_policy_t_WIFI_COUNTRY_POLICY_MANUAL,
    };
    let mut got = wifi_country_t { cc: [0; 3], schan: 0, nchan: 0, max_tx_power: 0, policy: 0 };
    // SAFETY: the driver is initialised (a controller exists); both calls take a pointer to a caller-owned struct and
    // copy it.
    let ok = unsafe { esp_wifi_set_country(&want) == 0 && esp_wifi_get_country(&mut got) == 0 };
    let got = ok.then_some(Country {
        code: [got.cc[0], got.cc[1]],
        first: got.schan,
        channels: got.nchan,
        manual: got.policy == want.policy,
    });
    if !holds(got) {
        say(format_args!("c6 wifi: country not applied (driver holds {got:?}), nothing sent"));
    }
    holds(got)
}

fn station_mac() -> [u8; 6] {
    use esp_wifi_sys_esp32c6::include::{esp_wifi_get_mac, wifi_interface_t_WIFI_IF_STA};
    let mut mac = [0u8; 6];
    // SAFETY: the driver is initialised; it writes six bytes into `mac`.
    let _ = unsafe { esp_wifi_get_mac(wifi_interface_t_WIFI_IF_STA, mac.as_mut_ptr()) };
    mac
}

/// Disconnect (a deauthentication on air when associated; it also cancels an attempt in progress), then drop the controller:
/// Wi-Fi stops and deinitialises, whether the driver confirmed the disconnect or not.
fn leave(ctl: &mut Option<WifiController<'static>>) {
    if let Some(mut w) = ctl.take() {
        if within(w.disconnect_async(), LEAVE_LIMIT_MS, || false).is_err() {
            say(format_args!("c6 wifi: disconnect not confirmed, stopping"));
        }
        drop(w);
        say(format_args!("c6 wifi: stopped"));
    }
}

/// While up: a disconnect within `WATCH_MS` is a lost link (retried after the backoff).
fn watch(
    st: &mut Station,
    w: &mut WifiController<'static>,
    ifc: &mut Option<esp_radio::wifi::Interface>,
    pace: &mut Pace,
) {
    let lost = {
        let mut f = core::pin::pin!(w.wait_for_disconnect_async());
        let mut cx = core::task::Context::from_waker(core::task::Waker::noop());
        let until = ms().wrapping_add(WATCH_MS);
        loop {
            if let core::task::Poll::Ready(r) = core::future::Future::poll(f.as_mut(), &mut cx) {
                // NotConnected: the event came while nobody listened; the link is gone all the same
                break Some(r.map_or(0, |d| reason_code(d.reason)));
            }
            if ms().wrapping_sub(until) < (1 << 31) {
                break None;
            }
            // frames both ways between the air and the link's Ethernet channel; quickly again while they move and a little longer
            let (moved, sent) = ifc.as_mut().map_or((false, false), net_pump);
            // after the frames: the P4's goes out first, then the radio wakes
            if MAY_SLEEP {
                let screen_on = backlight::Ledc.level().0 > 0;
                if let Some(mode) = st.ps().step(screen_on, sent, ms()) {
                    set_power_save(st, mode);
                }
            }
            #[cfg(feature = "ble")]
            crate::ble::step(false);
            threads::sleep_ms(pace.rest_ms(moved, ms()));
        }
    };
    if let Some(reason) = lost {
        st.failed(reason, ms());
        stay_awake(st);
    }
}

/// A longer frame than esp-radio's own buffer would restart this chip (`.cargo/config.toml` sets the size).
const _: () = {
    let Ok(mtu) = usize::from_str_radix(env!("ESP_RADIO_CONFIG_WIFI_MTU"), 10) else { panic!("not a number") };
    assert!(mtu >= lichen_link::net::MAX_ETH);
};

/// One pass over the station's data path: what the air delivered goes to the P4, what the P4 sent goes to the air. A bounded
/// number of frames each way, so the watch keeps its other duties. Returns whether anything moved, and whether a frame of the
/// P4's went to the driver.
fn net_pump(ifc: &mut esp_radio::wifi::Interface) -> (bool, bool) {
    const PASS: usize = 8;
    let mut moved = false;
    for _ in 0..PASS {
        // a full queue toward the P4: leave the rest in the driver until the SDIO thread has drained one (#770). Only for a P4
        // that reads: without one the frames are taken and thrown away, or `RX_QUEUE` of them would hold 44 KB of the radio heap
        if !sdio::net_room() {
            break;
        }
        // the reply token is not used
        let Some((rx, _)) = ifc.receive() else { break };
        rx.consume_token(|d| {
            let _ = sdio::net_put(d);
        });
        moved = true;
    }
    let mut buf = [0u8; lichen_link::net::MAX_ETH];
    let mut sent = false;
    for _ in 0..PASS {
        // the driver first: while it has no room, a frame waits in the queue, whose credits then hold the P4 back
        let Some(tx) = ifc.transmit() else { break };
        let Some(n) = sdio::net_take(&mut buf) else { break };
        tx.consume_token(n, |b| {
            if let (Some(d), Some(s)) = (b.get_mut(..n), buf.get(..n)) {
                d.copy_from_slice(s);
            }
        });
        sent = true;
    }
    (moved || sent, sent)
}

/// The IEEE / IDF reason code of a disconnect (esp-radio keeps its own mapping private): the ones a bench reads, 1
/// (unspecified) for the rest.
fn reason_code(r: DisconnectReason) -> u16 {
    use DisconnectReason as R;
    match r {
        R::AuthenticationExpired => 2,
        R::AuthenticationLeave => 3,
        R::DisassociatedDueToInactivity => 4,
        R::AssociationLeave => 8,
        R::MicFailure => 14,
        R::FourWayHandshakeTimeout => 15,
        R::_802_1xAuthenticationFailed => 23,
        R::MissingAcks => 34,
        R::Timeout => 39,
        R::BeaconTimeout => 200,
        R::NoAccessPointFound => 201,
        R::AuthenticationFailed => 202,
        R::AssociationFailed => 203,
        R::HandshakeTimeout => 204,
        R::ConnectionFailed => 205,
        R::NoAccessPointFoundWithCompatibleSecurity => 210,
        _ => 1,
    }
}
