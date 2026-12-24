extern crate std;
use super::*;
use crate::apppkg::TrustStore;
use crate::ipc::{Answer, Caller, Port, Req, Router, Rx};
use crate::nor::Nor;
use lichen_abi::manifest::{cap, effective_caps, Origin};
use lichen_abi::msg::encode;
use lichen_abi::svc::system::RADIO_SWITCHES;
use lichen_abi::svc::system::{
    ClockState, LinkState, Psk, ScanState, TimeInfo, TimeSource, WifiAuth, WifiFail, WifiSta, WIFI_SSID_MAX,
};
use lichen_abi::svc::system::{Notice, VALUE_MAX};
use std::string::String;
use std::vec;
use std::vec::Vec;

/// A flash whose `fail_in`th program from now lands and then reports an error (a write that read back wrong, or a
/// timeout after the cells were written).
struct Flaky<'a> {
    nor: Nor<'a>,
    fail_in: Option<usize>,
    /// The `flip_in`th read from now has one bit wrong.
    flip_in: Option<usize>,
    /// No read works.
    unreadable: bool,
    /// Reads so far, and whether the one that goes wrong does so in its last byte instead of its first.
    reads: usize,
    flip_end: bool,
}

impl settings::Flash for Flaky<'_> {
    fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), settings::Error> {
        if self.unreadable {
            return Err(settings::Error::Flash);
        }
        settings::Flash::read(&mut self.nor, offset, buf)?;
        self.reads += 1;
        if let Some(n) = self.flip_in {
            self.flip_in = n.checked_sub(1).filter(|&n| n > 0);
            if n == 1 {
                let at = if self.flip_end { buf.len() - 1 } else { 0 };
                buf[at] ^= 1;
            }
        }
        Ok(())
    }
    fn erase(&mut self, offset: u32) -> Result<(), settings::Error> {
        settings::Flash::erase(&mut self.nor, offset)
    }
    fn program(&mut self, offset: u32, data: &[u8]) -> Result<(), settings::Error> {
        settings::Flash::program(&mut self.nor, offset, data)?;
        match self.fail_in {
            Some(1) => {
                self.fail_in = None;
                Err(settings::Error::Flash)
            }
            Some(n) => {
                self.fail_in = Some(n - 1);
                Ok(())
            }
            None => Ok(()),
        }
    }
}

struct TestHost<'a> {
    nor: Flaky<'a>,
    logs: Vec<(u32, Level, String)>,
    changed: Vec<(String, Vec<u8>)>,
    power: Option<PowerOp>,
    now: u32,
    net: Option<lichen_abi::svc::system::Net>,
    wifi: Option<WifiModel>,
    up: Option<lichen_abi::svc::updater::Phase>,
    up_paths: Vec<String>,
    job: crate::instjob::InstallJob,
    removal: crate::rmjob::RemoveJob,
    /// What `notices_changed` was last told.
    unread: bool,
    /// What `alert_clear` answers, and the processes `name_of` knows.
    clear: bool,
    names: Vec<(u32, &'static str)>,
    /// Whether the last question about the screensaver came with `cap::SHELL`.
    asked_as_shell: Option<bool>,
}

/// A station that keeps what it is told, for the Wi-Fi ops.
#[derive(Default)]
struct WifiModel {
    scans: u8,
    busy: bool,
    aps: Vec<(Vec<u8>, i8, u8, WifiAuth)>,
    joined: Option<(Vec<u8>, Vec<u8>)>,
    saved: Vec<(Vec<u8>, bool)>,
}

impl<'a> Host for TestHost<'a> {
    type Flash = Flaky<'a>;
    fn notices_changed(&mut self, any: bool) {
        self.unread = any;
    }
    fn lock_state(&mut self) -> Option<(bool, u8)> {
        Some((false, 0))
    }
    fn alert_clear(&mut self) -> bool {
        self.clear
    }
    fn name_of(&mut self, pid: u32, out: &mut [u8; lichen_abi::svc::proc::NAME_MAX]) -> Result<usize, isize> {
        if pid == STARTING {
            return Err(err::EAGAIN);
        }
        let name = self.names.iter().find(|n| n.0 == pid).map_or("", |n| n.1);
        out[..name.len()].copy_from_slice(name.as_bytes());
        Ok(name.len())
    }
    fn saving(&mut self, shell: bool) -> bool {
        self.asked_as_shell = Some(shell);
        false
    }
    fn flash(&mut self) -> &mut Flaky<'a> {
        &mut self.nor
    }
    fn sysinfo(&self) -> SysInfo<'static> {
        SysInfo {
            build: "fw-test",
            abi: 2,
            uptime_us: 5,
            cpu_mhz: 360,
            psram_bytes: 32 << 20,
            flash_bytes: 16 << 20,
            slot: 0,
        }
    }
    fn health(&self) -> Health {
        Health {
            internal_free: 1,
            psram_free: 2,
            procs: 3,
            faults: 4,
            temp_mc: 5,
            battery_mv: 0,
            storage_degraded: false,
        }
    }
    fn c6(&self) -> C6<'static> {
        C6 { state: LinkState::Off, fw: "", resets: 0 }
    }
    fn log_read(&mut self, from: u32, out: &mut [u8]) -> Option<(u32, usize, u32)> {
        const TEXT: &[u8] = b"kernel: boot\nkernel: last crash: none\n";
        let at = (from as usize).min(TEXT.len());
        let n = (TEXT.len() - at).min(out.len());
        out[..n].copy_from_slice(&TEXT[at..at + n]);
        Some((at as u32, n, TEXT.len() as u32))
    }
    fn updater_status(&self) -> Option<lichen_abi::svc::updater::Status<'static>> {
        use lichen_abi::svc::updater::{Phase, SlotState, Status};
        Some(Status {
            phase: self.up.unwrap_or(Phase::Idle),
            slot: 0,
            version: 5,
            running: SlotState::Good,
            other: SlotState::Empty,
            preferred: 0,
            c6_fw: 0,
            progress: 0,
            reason: "",
        })
    }
    fn updater_install(&mut self, i: &lichen_abi::svc::updater::Install<'_>) -> Result<(), isize> {
        if self.up.is_some() {
            return Err(err::EBUSY);
        }
        self.up = Some(lichen_abi::svc::updater::Phase::Manifest);
        self.up_paths = vec![i.manifest.into(), i.image.into(), i.c6.into()];
        Ok(())
    }
    fn pkg_install(&mut self, _pid: u32, id: &str) -> Result<(), isize> {
        self.job.begin(id).map_err(|e| if e == "busy" { err::EBUSY } else { err::EINVAL })
    }
    fn app_remove(&mut self, pid: u32, id: &str) -> Result<(), isize> {
        match self.removal.ask(pid, id, Default::default())? {
            crate::rmjob::Ask::Start => Err(err::EINPROGRESS),
            crate::rmjob::Ask::Removed => Ok(()),
        }
    }
    fn pkg_status<'v>(
        &mut self,
        _pid: u32,
        val: &'v mut [u8; VALUE_MAX],
    ) -> Option<lichen_abi::svc::pkginstall::PkgStatus<'v>> {
        Some(self.job.status(val))
    }
    fn publishers(&self) -> Option<TrustStore> {
        Some(*self.job.store())
    }
    fn set_publishers(&mut self, store: TrustStore) {
        self.job.restore(store);
    }
    fn updater_abort(&mut self) -> Result<(), isize> {
        self.up.take().map(|_| ()).ok_or(err::ENOENT)
    }
    fn net(&self) -> Option<lichen_abi::svc::system::Net> {
        self.net
    }
    fn wifi_scan(&mut self) -> Result<(), isize> {
        let w = self.wifi.as_mut().ok_or(err::ENOTSUP)?;
        if w.busy {
            return Err(err::EBUSY);
        }
        w.scans += 1;
        Ok(())
    }
    fn wifi_status(&self) -> Option<WifiStatus> {
        let w = self.wifi.as_ref()?;
        Some(WifiStatus {
            sta: WifiSta::Off,
            fail: WifiFail::None,
            halted: false,
            wanted: w.joined.is_some(),
            rssi: 0,
            channel: 0,
            scan: ScanState::Done,
            scan_count: w.aps.len() as u8,
        })
    }
    fn wifi_ap(&self, index: u8, ssid: &mut [u8; WIFI_SSID_MAX]) -> Result<Option<ApRow>, isize> {
        let w = self.wifi.as_ref().ok_or(err::ENOTSUP)?;
        Ok(w.aps.get(usize::from(index)).map(|(n, rssi, channel, auth)| {
            ssid[..n.len()].copy_from_slice(n);
            ApRow { ssid_len: n.len() as u8, rssi: *rssi, channel: *channel, auth: *auth }
        }))
    }
    fn wifi_join(&mut self, ssid: &[u8], psk: &[u8]) -> Result<(), isize> {
        self.wifi.as_mut().ok_or(err::ENOTSUP)?.joined = Some((ssid.to_vec(), psk.to_vec()));
        Ok(())
    }
    fn wifi_saved(&mut self, index: u8, ssid: &mut [u8; WIFI_SSID_MAX]) -> Result<Option<(u8, bool)>, isize> {
        let w = self.wifi.as_ref().ok_or(err::ENOTSUP)?;
        Ok(w.saved.get(usize::from(index)).map(|(n, a)| {
            ssid[..n.len()].copy_from_slice(n);
            (n.len() as u8, *a)
        }))
    }
    fn wifi_forget(&mut self, ssid: &[u8]) -> Result<(), isize> {
        let w = self.wifi.as_mut().ok_or(err::ENOTSUP)?;
        let at = w.saved.iter().position(|(n, _)| n == ssid).ok_or(err::ENOENT)?;
        w.saved.remove(at);
        Ok(())
    }
    fn wifi_join_saved(&mut self, ssid: &[u8]) -> Result<(), isize> {
        let w = self.wifi.as_mut().ok_or(err::ENOTSUP)?;
        w.saved.iter().find(|(n, _)| n == ssid).ok_or(err::ENOENT)?;
        w.joined = Some((ssid.to_vec(), Vec::new()));
        Ok(())
    }
    fn wifi_leave(&mut self) -> Result<(), isize> {
        self.wifi.as_mut().ok_or(err::ENOTSUP)?.joined = None;
        Ok(())
    }
    fn now_ms(&self) -> u32 {
        self.now
    }
    fn mono_us(&self) -> u64 {
        u64::from(self.now) * 1000
    }
    fn setting_changed(&mut self, key: &str, value: &[u8]) {
        self.changed.push((key.into(), value.to_vec()));
    }
    fn log(&mut self, pid: u32, level: Level, text: &str) {
        self.logs.push((pid, level, text.into()));
    }
    fn power(&mut self, op: PowerOp) -> Result<(), isize> {
        match (op, self.power) {
            (PowerOp::Reboot, None) => {
                self.power = Some(op);
                Ok(())
            }
            (PowerOp::Reboot, Some(_)) => Err(err::EBUSY),
            _ => Err(err::ENOTSUP),
        }
    }
}

fn svc(ram: &mut [u8]) -> SystemSvc<TestHost<'_>> {
    SystemSvc::new(TestHost {
        nor: Flaky {
            nor: Nor::new(0, ram).unwrap(),
            fail_in: None,
            flip_in: None,
            unreadable: false,
            reads: 0,
            flip_end: false,
        },
        logs: Vec::new(),
        changed: Vec::new(),
        power: None,
        now: 0,
        net: None,
        wifi: None,
        up: None,
        up_paths: Vec::new(),
        job: crate::instjob::InstallJob::new(),
        removal: crate::rmjob::RemoveJob::new(),
        unread: false,
        clear: false,
        names: Vec::new(),
        asked_as_shell: None,
    })
}

/// What a core app from flash asks for and gets (the settings app: write, secrets, power).
const CORE: u32 = effective_caps(cap::SETTINGS_WRITE | cap::SETTINGS_READ_SECRET | cap::POWER, Origin::System);
/// The same manifest loaded from SD.
const SD: u32 = effective_caps(cap::ALL, Origin::Sd);

fn conn(caps: u32) -> ConnInfo {
    ConnInfo { conn: 1, client: 0, pid: 42, badge: 0, caps }
}

/// One call; the reply is handed to `check` while its borrow of the buffer lives.
fn call<H: Host>(s: &mut SystemSvc<H>, caps: u32, r: Request, check: impl FnOnce(Reply)) -> Result<(), isize> {
    let mut buf = [0u8; MSG_MAX];
    let n = encode(&r, 9, &mut buf).unwrap();
    match s.call(id::SYSTEM, &conn(caps), &mut buf, n, Moved::NONE, false) {
        SvcOut::Reply { len, give } => {
            assert_eq!(give, Moved::NONE);
            let (h, p) = decode::<Reply>(&buf[..len as usize]).unwrap();
            assert_eq!(h.txn, 9);
            check(p.unwrap());
            Ok(())
        }
        SvcOut::Fail(e) => Err(e),
        SvcOut::Hold => panic!("held"),
    }
}

fn get<H: Host>(s: &mut SystemSvc<H>, caps: u32, key: &str) -> Result<Vec<u8>, isize> {
    let mut v = Vec::new();
    call(s, caps, Request::SettingGet { key }, |r| match r {
        Reply::Setting { value } => v = value.to_vec(),
        other => panic!("{other:?}"),
    })?;
    Ok(v)
}

fn set<H: Host>(s: &mut SystemSvc<H>, caps: u32, key: &str, value: &[u8]) -> Result<(), isize> {
    call(s, caps, Request::SettingSet { key, value }, |r| assert_eq!(r, Reply::SettingSet))
}

#[test]
fn a_set_round_trips_through_the_service_and_survives_a_new_service_on_the_same_flash() {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    {
        let mut s = svc(&mut ram);
        assert_eq!(get(&mut s, CORE, "display.brightness"), Err(err::ENOENT));
        set(&mut s, CORE, "display.brightness", b"70").unwrap();
        set(&mut s, CORE, "net.wifi.psk", b"hunter22").unwrap();
        assert_eq!(get(&mut s, CORE, "display.brightness"), Ok(b"70".to_vec()));
        assert_eq!(get(&mut s, 0, "display.brightness"), Ok(b"70".to_vec()), "a public key needs no cap");
    }
    // the reboot: a fresh service opens the store from the same flash
    let mut s = svc(&mut ram);
    assert_eq!(get(&mut s, CORE, "display.brightness"), Ok(b"70".to_vec()));
    assert_eq!(get(&mut s, CORE, "net.wifi.psk"), Ok(b"hunter22".to_vec()));
}

#[test]
fn a_consumer_hears_of_every_stored_value_and_of_no_refused_one() {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    set(&mut s, CORE, "display.brightness", b"30").unwrap();
    set(&mut s, CORE, "display.brightness", b"").unwrap();
    assert_eq!(set(&mut s, SD, "display.brightness", b"1"), Err(err::EPERM));
    assert_eq!(set(&mut s, CORE, "radio.bt", b"1"), Err(err::EROFS));
    assert_eq!(set(&mut s, CORE, "radio.wifi", b"yes"), Err(err::EINVAL));
    let heard =
        [(String::from("display.brightness"), b"30".to_vec()), (String::from("display.brightness"), Vec::new())];
    assert_eq!(s.host().changed, heard);
    // the kernel's own read at boot: the value, or None for a key that is not set
    set(&mut s, CORE, "display.timeout", b"15").unwrap();
    let mut v = [0u8; VALUE_MAX];
    let n = s.stored("display.timeout", &mut v).unwrap();
    assert_eq!(&v[..n], b"15");
    assert_eq!(s.stored("display.brightness", &mut v), None);
}

#[test]
fn key_classes_are_refused_by_origin() {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    set(&mut s, CORE, "net.wifi.psk", b"secret").unwrap();
    // an SD app, whatever its manifest asked for: no write, no secret read; public reads only
    assert_eq!(SD & (cap::SETTINGS_WRITE | cap::SETTINGS_READ_SECRET | cap::POWER), 0);
    assert_eq!(set(&mut s, SD, "display.brightness", b"1"), Err(err::EPERM));
    assert_eq!(get(&mut s, SD, "net.wifi.psk"), Err(err::EPERM));
    assert_eq!(get(&mut s, SD, "made.up.key"), Err(err::EPERM), "an unknown key is secret");
    assert_eq!(get(&mut s, SD, "ui.theme"), Err(err::ENOENT), "public, just not set");
    // a core app without SETTINGS_WRITE in its manifest is refused just the same
    let read_only_core = effective_caps(cap::SETTINGS_READ_SECRET, Origin::System);
    assert_eq!(set(&mut s, read_only_core, "ui.theme", b"dark"), Err(err::EPERM));
    assert_eq!(get(&mut s, read_only_core, "net.wifi.psk"), Ok(b"secret".to_vec()));
    // radio keys: read-only for everyone, a core app with SETTINGS_WRITE included, but for the three switches
    for key in ["radio.bt", "radio.wifi.psk", "radio.other"] {
        assert_eq!(set(&mut s, CORE, key, b"1"), Err(err::EROFS), "{key}");
    }
    assert_eq!(set(&mut s, CORE, "radio.lora.key", b"k"), Err(err::EROFS));
    // the refused writes wrote nothing
    assert_eq!(get(&mut s, CORE, "display.brightness"), Err(err::ENOENT));
}

#[test]
fn store_errors_map_to_errnos() {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    assert_eq!(set(&mut s, CORE, "Bad Key", b"1"), Err(err::EINVAL));
    for i in 0..crate::settings::KEYS {
        s.host().now += SET_WINDOW_MS; // one SET per window: the budget is not what this test is about
        set(&mut s, CORE, &std::format!("k.{i}"), b"v").unwrap();
    }
    s.host().now += SET_WINDOW_MS;
    assert_eq!(set(&mut s, CORE, "k.more", b"v"), Err(err::ENOSPC));
    // a flash that fails: EIO, and the store opens once the flash answers
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = SystemSvc::new(TestHost {
        nor: Flaky {
            nor: Nor::new(0x10_0000, &mut ram).unwrap(),
            fail_in: None,
            flip_in: None,
            unreadable: false,
            reads: 0,
            flip_end: false,
        },
        logs: Vec::new(),
        changed: Vec::new(),
        power: None,
        now: 0,
        net: None,
        wifi: None,
        up: None,
        up_paths: Vec::new(),
        job: crate::instjob::InstallJob::new(),
        removal: crate::rmjob::RemoveJob::new(),
        unread: false,
        clear: false,
        names: Vec::new(),
        asked_as_shell: None,
    });
    assert_eq!(get(&mut s, CORE, "ui.theme"), Err(err::EIO), "the window is not where the store reads");
    let (sw, how) = s.radio_switches();
    assert_eq!((sw.airplane(), sw.wifi(), sw.lora()), (true, false, false), "a store that does not read: all off");
    assert_eq!(how, RadioRead::Failed);
}

#[test]
fn power_needs_the_cap_and_only_books_the_op() {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    let reboot = Request::Power { op: PowerOp::Reboot };
    assert_eq!(call(&mut s, SD, reboot, |_| {}), Err(err::EPERM));
    assert_eq!(s.host().power, None, "refused before the host saw it");
    call(&mut s, CORE, reboot, |r| assert_eq!(r, Reply::PowerAccepted)).unwrap();
    assert_eq!(s.host().power, Some(PowerOp::Reboot));
    assert_eq!(call(&mut s, CORE, reboot, |_| {}), Err(err::EBUSY), "the host's answer passes through");
    for op in [PowerOp::PowerOff, PowerOp::Sleep] {
        assert_eq!(call(&mut s, CORE, Request::Power { op }, |_| {}), Err(err::ENOTSUP), "{op:?}");
    }
}

#[test]
fn the_log_history_needs_its_cap_and_answers_from_the_offset() {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    let ask = Request::LogRead { offset: 0 };
    assert_eq!(call(&mut s, SD, ask, |_| {}), Err(err::EPERM), "an SD app never reads it");
    assert_eq!(call(&mut s, CORE, ask, |_| {}), Err(err::EPERM), "nor does a core app without LOGS");
    let logs = CORE | cap::LOGS;
    call(&mut s, logs, ask, |r| {
        assert!(matches!(r, Reply::LogChunk { at: 0, total: 38, data } if data.starts_with(b"kernel: boot")), "{r:?}");
    })
    .unwrap();
    call(&mut s, logs, Request::LogRead { offset: 30 }, |r| {
        assert!(matches!(r, Reply::LogChunk { at: 30, total: 38, data } if data.len() == 8));
    })
    .unwrap();
}

#[test]
fn reads_log_and_unserved_ops() {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    call(&mut s, SD, Request::SysInfo, |r| assert!(matches!(r, Reply::SysInfo(i) if i.build == "fw-test"))).unwrap();
    call(&mut s, SD, Request::Health, |r| assert!(matches!(r, Reply::Health(h) if h.procs == 3))).unwrap();
    call(&mut s, SD, Request::C6Status, |r| assert!(matches!(r, Reply::C6(_)))).unwrap();
    call(&mut s, SD, Request::Log { level: Level::Warn, text: "hi" }, |r| assert_eq!(r, Reply::Logged)).unwrap();
    assert_eq!(s.host().logs, [(42, Level::Warn, String::from("hi"))]);
    assert_eq!(call(&mut s, SD, Request::NetStatus, |_| {}), Err(err::ENOTSUP));
    // UPDATE is gated before it is found unserved
    let upd = Request::Update { op: lichen_abi::svc::system::UpdateOp::Check };
    assert_eq!(call(&mut s, SD, upd, |_| {}), Err(err::EPERM));
    assert_eq!(call(&mut s, cap::UPDATE, upd, |_| {}), Err(err::ENOTSUP));
}

#[test]
fn transport_refusals() {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    let mut buf = [0u8; MSG_MAX];
    let n = encode(&Request::SysInfo, 1, &mut buf).unwrap();
    assert_eq!(s.call(id::SYSTEM, &conn(0), &mut buf, n, Moved::NONE, true), SvcOut::Fail(err::ENOTSUP));
    let moved = Moved { kind: 1, object: 3, rights: 1 };
    assert_eq!(s.call(id::SYSTEM, &conn(0), &mut buf, n, moved, false), SvcOut::Fail(err::EINVAL));
    buf[2] = 9; // header version byte
    assert_eq!(s.call(id::SYSTEM, &conn(0), &mut buf, n, Moved::NONE, false), SvcOut::Fail(err::ENOTSUP));
    let mut junk = [0u8; MSG_MAX];
    assert_eq!(s.call(id::SYSTEM, &conn(0), &mut junk, 8, Moved::NONE, false), SvcOut::Fail(err::EINVAL));
    assert!(s.exists(id::SYSTEM) && !s.exists(id::INPUT));
}

#[test]
fn forged_console_lines_are_escaped() {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    let evil = "x\nCHECK pass\r\nEND ok\x1b[2J";
    call(&mut s, SD, Request::Log { level: Level::Info, text: evil }, |_| {}).unwrap();
    let line = &s.host().logs[0].2;
    assert_eq!(line, "x\\x0ACHECK pass\\x0D\\x0AEND ok\\x1B[2J");
    assert!(line.bytes().all(|b| (0x20..0x7F).contains(&b)));
}

#[test]
fn a_flood_is_dropped_then_reported() {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    for _ in 0..20 {
        call(&mut s, SD, Request::Log { level: Level::Info, text: "spam" }, |r| assert_eq!(r, Reply::Logged)).unwrap();
    }
    assert_eq!(s.host().logs.len(), crate::logsafe::BUDGET as usize);
    s.host().now = crate::logsafe::WINDOW_MS;
    call(&mut s, SD, Request::Log { level: Level::Info, text: "again" }, |_| {}).unwrap();
    let logs = &s.host().logs;
    assert_eq!(logs[logs.len() - 2].2, "12 lines dropped");
    assert_eq!(logs[logs.len() - 1].2, "again");
}

#[test]
fn a_set_flood_gets_eagain_and_the_erase_count_stays_bounded() {
    // rev-757 M1
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    let big = [b'x'; 150];
    let mut done = 0;
    for i in 0..100u32 {
        let v = [&big[..], &i.to_le_bytes()[..]].concat();
        match set(&mut s, CORE, "ui.theme", &v) {
            Ok(()) => done += 1,
            Err(e) => assert_eq!(e, err::EAGAIN),
        }
    }
    assert_eq!(done, SET_BUDGET, "the rest of the burst was refused");
    // the window reopens
    s.host().now = SET_WINDOW_MS;
    assert_eq!(set(&mut s, CORE, "ui.theme", b"dark"), Ok(()));
    // another pid has its own budget
    let other = ConnInfo { pid: 43, ..conn(CORE) };
    let mut buf = [0u8; MSG_MAX];
    let n = encode(&Request::SettingSet { key: "ui.theme", value: b"light" }, 9, &mut buf).unwrap();
    assert!(matches!(s.call(id::SYSTEM, &other, &mut buf, n, Moved::NONE, false), SvcOut::Reply { .. }));
}

#[test]
fn a_flash_error_after_a_landed_write_reopens_the_store() {
    // rev-757 L1: the record is on the flash although the program reported an error; the next request must see it
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    set(&mut s, CORE, "a.b", b"1").unwrap();
    s.host().now += SET_WINDOW_MS;
    s.host().nor.fail_in = Some(1);
    assert_eq!(set(&mut s, CORE, "c.d", b"2"), Err(err::EIO));
    assert_eq!(get(&mut s, CORE, "c.d"), Ok(b"2".to_vec()), "reopened from the flash, not the stale index");
    assert_eq!(get(&mut s, CORE, "a.b"), Ok(b"1".to_vec()));
}

#[test]
fn a_secret_key_is_set_or_deleted_only_with_the_secret_cap() {
    // rev-757 L3
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    set(&mut s, CORE, "net.wifi.psk", b"secret").unwrap();
    let writer = effective_caps(cap::SETTINGS_WRITE, Origin::System);
    assert_eq!(set(&mut s, writer, "net.wifi.psk", b"secret"), Err(err::EPERM), "no equality oracle");
    assert_eq!(set(&mut s, writer, "net.wifi.psk", b"guess"), Err(err::EPERM));
    assert_eq!(set(&mut s, writer, "net.wifi.psk", b""), Err(err::EPERM), "no delete");
    assert_eq!(set(&mut s, writer, "ui.theme", b"dark"), Ok(()), "a public key needs only the write cap");
    assert_eq!(get(&mut s, CORE, "net.wifi.psk"), Ok(b"secret".to_vec()));
}

const UTC: u64 = crate::clock::MIN_UTC_US + 1_000_000_000_000;

fn time(s: &mut SystemSvc<TestHost<'_>>, caps: u32) -> TimeInfo {
    let mut t = None;
    call(s, caps, Request::TimeGet, |r| match r {
        Reply::Time(i) => t = Some(i),
        other => panic!("{other:?}"),
    })
    .unwrap();
    t.unwrap()
}

#[test]
fn the_wall_clock_is_unknown_until_set_and_only_the_cap_sets_it() {
    let mut ram = vec![0xFF; 3 * settings::SECTOR as usize];
    let mut s = svc(&mut ram);
    // any caller, even from SD, reads; the clock says unknown rather than uptime
    s.host().now = 5_000;
    let t = time(&mut s, SD);
    assert_eq!((t.state, t.utc_us), (ClockState::Unknown, 0));
    let set = Request::TimeSet { utc_us: UTC, source: TimeSource::Manual, uncertainty_us: 1000 };
    assert_eq!(call(&mut s, SD, set, |_| ()), Err(err::EPERM));
    assert_eq!(call(&mut s, CORE, set, |_| ()), Err(err::EPERM), "SETTINGS_WRITE is not TIME_SET");
    assert_eq!(time(&mut s, SD).state, ClockState::Unknown);
    let owner = effective_caps(cap::TIME_SET, Origin::System);
    call(&mut s, owner, set, |r| assert!(matches!(r, Reply::TimeSet(i) if i.state == ClockState::Estimated))).unwrap();
    s.host().now = 6_000; // one second later (the test host's ms)
    let t = time(&mut s, SD);
    assert_eq!((t.state, t.source), (ClockState::Estimated, TimeSource::Manual));
    assert_eq!(t.utc_us, UTC + 1_000_000);
    assert_eq!(effective_caps(cap::TIME_SET, Origin::Sd), 0, "no SD app can hold it");
}

#[test]
fn time_set_refuses_broken_sources_and_unauthenticated_overrides() {
    let mut ram = vec![0xFF; 3 * settings::SECTOR as usize];
    let mut s = svc(&mut ram);
    let owner = effective_caps(cap::TIME_SET, Origin::System);
    for (utc_us, source) in [(0, TimeSource::Manual), (UTC, TimeSource::Rtc), (UTC, TimeSource::None)] {
        let r = Request::TimeSet { utc_us, source, uncertainty_us: 0 };
        assert_eq!(call(&mut s, owner, r, |_| ()), Err(err::EINVAL));
    }
    assert_eq!(time(&mut s, owner).state, ClockState::Unknown);
    let auth = Request::TimeSet { utc_us: UTC, source: TimeSource::NetworkAuth, uncertainty_us: 1000 };
    call(&mut s, owner, auth, |_| ()).unwrap();
    assert_eq!(time(&mut s, owner).state, ClockState::Trusted);
    let spoof = Request::TimeSet { utc_us: UTC + 9_000_000_000, source: TimeSource::Network, uncertainty_us: 0 };
    assert_eq!(call(&mut s, owner, spoof, |_| ()), Err(err::EBUSY));
}

#[test]
fn net_status_answers_the_station_state_where_the_kernel_has_wifi() {
    use lichen_abi::svc::system::{Net, WifiState};
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    assert_eq!(call(&mut s, SD, Request::NetStatus, |_| {}), Err(err::ENOTSUP), "no Wi-Fi in this kernel");
    // `has_ip` is reserved: the kernel does not know addresses, whatever its host reports (the net service's job)
    let up = Net { wifi: WifiState::Connected, rssi: -58, has_ip: false };
    s.host().net = Some(up);
    call(&mut s, SD, Request::NetStatus, |r| assert_eq!(r, Reply::Net(up))).unwrap();
}

#[test]
fn wifi_ops_scan_list_join_leave_and_the_caps_they_need() {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    for r in [Request::WifiScan, Request::WifiStatus, Request::WifiAp { index: 0 }, Request::WifiLeave] {
        assert_eq!(call(&mut s, CORE, r, |_| {}), Err(err::ENOTSUP), "{r:?}: no Wi-Fi in this kernel");
    }
    s.host().wifi = Some(WifiModel {
        aps: vec![(b"lab".to_vec(), -50, 6, WifiAuth::Wpa2), (Vec::new(), -80, 11, WifiAuth::Open)],
        ..WifiModel::default()
    });
    call(&mut s, CORE, Request::WifiScan, |r| assert_eq!(r, Reply::WifiScanAsked)).unwrap();
    assert_eq!(s.host().wifi.as_ref().unwrap().scans, 1);
    s.host().wifi.as_mut().unwrap().busy = true;
    assert_eq!(call(&mut s, CORE, Request::WifiScan, |_| {}), Err(err::EBUSY));
    call(&mut s, CORE, Request::WifiAp { index: 0 }, |r| {
        assert_eq!(
            r,
            Reply::WifiAp(lichen_abi::svc::system::WifiAp {
                ssid: b"lab",
                rssi: -50,
                channel: 6,
                auth: WifiAuth::Wpa2
            })
        )
    })
    .unwrap();
    call(&mut s, CORE, Request::WifiAp { index: 1 }, |r| match r {
        Reply::WifiAp(a) => assert!(a.ssid.is_empty() && a.auth == WifiAuth::Open),
        other => panic!("{other:?}"),
    })
    .unwrap();
    assert_eq!(call(&mut s, CORE, Request::WifiAp { index: 2 }, |_| {}), Err(err::ENOENT));
    // join: well-formed credentials only, and the host keeps what the app sent
    let bad = Request::WifiJoin { ssid: b"lab", psk: Psk(b"short") };
    assert_eq!(call(&mut s, CORE, bad, |_| {}), Err(err::EINVAL));
    assert!(s.host().wifi.as_ref().unwrap().joined.is_none());
    let ok = Request::WifiJoin { ssid: b"lab", psk: Psk(b"correct horse") };
    call(&mut s, CORE, ok, |r| assert_eq!(r, Reply::WifiJoined)).unwrap();
    assert_eq!(s.host().wifi.as_ref().unwrap().joined, Some((b"lab".to_vec(), b"correct horse".to_vec())));
    call(&mut s, SD, Request::WifiStatus, |r| match r {
        Reply::Wifi(w) => {
            assert!(w.wanted && w.sta == WifiSta::Off && w.fail == WifiFail::None && w.scan == ScanState::Done)
        }
        other => panic!("{other:?}"),
    })
    .unwrap();
    call(&mut s, CORE, Request::WifiLeave, |r| assert_eq!(r, Reply::WifiLeft)).unwrap();
    assert!(s.host().wifi.as_ref().unwrap().joined.is_none());
    // an SD app may read the numbers and change nothing
    for r in [Request::WifiScan, Request::WifiAp { index: 0 }, ok, Request::WifiLeave] {
        assert_eq!(call(&mut s, SD, r, |_| {}), Err(err::EPERM), "{r:?}");
    }
    assert!(s.host().wifi.as_ref().unwrap().joined.is_none());
}

#[test]
fn a_join_leaves_no_passphrase_in_the_message_buffer() {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    s.host().wifi = Some(WifiModel::default());
    let psk = b"correct horse battery staple";
    for caps in [CORE, SD] {
        let mut buf = [0u8; MSG_MAX];
        let n = encode(&Request::WifiJoin { ssid: b"lab", psk: Psk(psk) }, 9, &mut buf).unwrap();
        let out = s.call(id::SYSTEM, &conn(caps), &mut buf, n, Moved::NONE, false);
        assert!(!buf.windows(psk.len()).any(|w| w == psk), "caps {caps:#x}: {out:?}");
    }
    // a bad join (refused before the host sees it) wipes too
    let mut buf = [0u8; MSG_MAX];
    let n = encode(&Request::WifiJoin { ssid: b"", psk: Psk(psk) }, 9, &mut buf).unwrap();
    let _ = s.call(id::SYSTEM, &conn(CORE), &mut buf, n, Moved::NONE, false);
    assert!(!buf.windows(psk.len()).any(|w| w == psk));
}

#[test]
fn saved_networks_list_forget_and_join_by_name_and_need_settings_write() {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    assert_eq!(call(&mut s, CORE, Request::WifiSaved { index: 0 }, |_| {}), Err(err::ENOTSUP));
    s.host().wifi =
        Some(WifiModel { saved: vec![(b"lab".to_vec(), true), (b"cafe".to_vec(), false)], ..WifiModel::default() });
    call(&mut s, CORE, Request::WifiSaved { index: 1 }, |r| {
        assert_eq!(r, Reply::WifiSaved { ssid: b"cafe", active: false })
    })
    .unwrap();
    assert_eq!(call(&mut s, CORE, Request::WifiSaved { index: 2 }, |_| {}), Err(err::ENOENT));
    call(&mut s, CORE, Request::WifiJoinSaved { ssid: b"cafe" }, |r| assert_eq!(r, Reply::WifiJoinedSaved)).unwrap();
    assert_eq!(s.host().wifi.as_ref().unwrap().joined.as_ref().map(|j| j.0.clone()), Some(b"cafe".to_vec()));
    assert_eq!(call(&mut s, CORE, Request::WifiJoinSaved { ssid: b"nope" }, |_| {}), Err(err::ENOENT));
    call(&mut s, CORE, Request::WifiForget { ssid: b"lab" }, |r| assert_eq!(r, Reply::WifiForgotten)).unwrap();
    assert_eq!(call(&mut s, CORE, Request::WifiForget { ssid: b"lab" }, |_| {}), Err(err::ENOENT));
    for r in [
        Request::WifiSaved { index: 0 },
        Request::WifiForget { ssid: b"cafe" },
        Request::WifiJoinSaved { ssid: b"cafe" },
    ] {
        assert_eq!(call(&mut s, SD, r, |_| {}), Err(err::EPERM), "{r:?}");
    }
}

/// #640: the updater ops. Status is open to any caller; install and abort need `cap::UPDATE`, which an SD app never
/// holds, and a path no job can carry is refused before the host sees it.
#[test]
fn the_updater_ops_are_gated_and_reach_the_host() {
    use lichen_abi::svc::updater::{Install, Phase};
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    let updater = effective_caps(cap::UPDATE, Origin::System);
    let ins = Install { manifest: "/update/m.sig", image: "/update/p4.bin", c6: "/update/c6.bin" };
    call(&mut s, SD, Request::UpdaterStatus, |r| assert!(matches!(r, Reply::UpdaterStatus(st) if st.version == 5)))
        .unwrap();
    assert_eq!(call(&mut s, SD, Request::UpdaterInstall(ins), |_| {}), Err(err::EPERM));
    assert_eq!(
        call(&mut s, CORE, Request::UpdaterInstall(ins), |_| {}),
        Err(err::EPERM),
        "settings is not the updater"
    );
    assert_eq!(s.host().up, None, "refused before the host saw it");
    let bad = Install { manifest: "no-slash", ..ins };
    assert_eq!(call(&mut s, updater, Request::UpdaterInstall(bad), |_| {}), Err(err::EINVAL));
    call(&mut s, updater, Request::UpdaterInstall(ins), |r| assert_eq!(r, Reply::UpdaterAccepted)).unwrap();
    assert_eq!(s.host().up, Some(Phase::Manifest));
    assert_eq!(s.host().up_paths, ["/update/m.sig", "/update/p4.bin", "/update/c6.bin"]);
    assert_eq!(call(&mut s, updater, Request::UpdaterInstall(ins), |_| {}), Err(err::EBUSY));
    assert_eq!(call(&mut s, SD, Request::UpdaterAbort, |_| {}), Err(err::EPERM));
    call(&mut s, updater, Request::UpdaterAbort, |r| assert_eq!(r, Reply::UpdaterAborted)).unwrap();
    assert_eq!(call(&mut s, updater, Request::UpdaterAbort, |_| {}), Err(err::ENOENT));
}

#[test]
fn the_sync_outcome_is_reported_by_a_time_set_holder_and_read_by_anyone_with_its_age() {
    use lichen_abi::svc::system::{SyncInfo, SyncOutcome};
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    let read = Request::TimeSync { report: SyncOutcome::None };
    call(&mut s, SD, read, |r| {
        assert_eq!(r, Reply::TimeSync(SyncInfo { outcome: SyncOutcome::None, age_s: u32::MAX }))
    })
    .unwrap();
    let report = Request::TimeSync { report: SyncOutcome::Failed };
    assert_eq!(call(&mut s, SD, report, |_| {}), Err(err::EPERM), "an app without TIME_SET cannot report");
    s.host().now = 1_000;
    let owner = effective_caps(cap::TIME_SET, Origin::System);
    call(&mut s, owner, report, |r| {
        assert_eq!(r, Reply::TimeSync(SyncInfo { outcome: SyncOutcome::Failed, age_s: 0 }))
    })
    .unwrap();
    s.host().now = 91_000;
    call(&mut s, SD, read, |r| assert_eq!(r, Reply::TimeSync(SyncInfo { outcome: SyncOutcome::Failed, age_s: 90 })))
        .unwrap();
    // a later plain read by the reporter does not overwrite the report
    call(&mut s, owner, read, |r| assert!(matches!(r, Reply::TimeSync(i) if i.outcome == SyncOutcome::Failed)))
        .unwrap();
}

/// An open install question and a trusted publisher: every op from every kind of caller leaves both as they were,
/// except a revoke (which needs SETTINGS_WRITE and only ever removes), so no call path trusts anyone (#864).
#[test]
fn no_system_op_confirms_or_adds_a_publisher() {
    use crate::apppkg::{publisher_id, PkgManifest, MANIFEST_MAX};
    use crate::sigdomain::{self, Domain, PublisherKey, MSG_MAX as SIG_MAX};
    use lichen_abi::svc::pkginstall::Phase as P;
    use sha2::{Digest, Sha256};
    let kp = ed25519_compact::KeyPair::from_seed(ed25519_compact::Seed::new([5; 32]));
    let key = PublisherKey(*kp.pk);
    let elf = include_bytes!("../elf/hello-place8.elf");
    let m = PkgManifest {
        publisher: publisher_id(&key),
        key,
        min_abi: 2,
        elf_len: elf.len() as u32,
        elf_sha256: Sha256::digest(elf).into(),
        name: "hello",
        version: "1.0.0",
        title: "Hello",
        icon: &[],
    };
    let mut b = [0u8; MANIFEST_MAX];
    let n = m.encode(&mut b).unwrap();
    let mut pkg = b[..n].to_vec();
    let mut tb = [0u8; SIG_MAX];
    pkg.extend(*kp.sk.sign(sigdomain::tagged(Domain::App, &b[..n], &mut tb).unwrap(), None));
    pkg.extend(elf);
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    let updater = effective_caps(cap::UPDATE, Origin::System);
    call(&mut s, updater, Request::PkgInstall { id: "hello" }, |r| assert_eq!(r, Reply::PkgAccepted)).unwrap();
    assert_eq!(s.host().job.arrived(Some(&pkg), None, 2, 0), crate::instjob::Step::Wait);
    call(&mut s, SD, Request::PkgStatus, |r| match r {
        Reply::PkgStatus(st) => assert_eq!((st.phase, st.title, st.version), (P::Asking, "Hello", "1.0.0")),
        _ => panic!(),
    })
    .unwrap();
    let requests = [
        Request::PkgInstall { id: "hello" },
        Request::PkgStatus,
        Request::Publishers { index: 0 },
        Request::PublisherRevoke { id: publisher_id(&key) },
        Request::UpdaterAbort,
        Request::SettingSet { key: "kernel.pub.0", value: &[1; 32] },
        Request::SettingSet { key: "kernel.pub.1", value: &[1; 32] },
    ];
    for caps in [0, SD, CORE, updater, effective_caps(cap::ALL, Origin::System)] {
        for r in requests {
            let _ = call(&mut s, caps, r, |_| {});
            assert_eq!(s.host().job.store().count(), 0, "{r:?} with {caps:#x}");
            assert_eq!(s.host().job.phase(), crate::instjob::Phase::Asking, "{r:?} with {caps:#x}");
        }
    }
    // the settings log's own key space has no publisher store reachable by name
    assert_eq!(get(&mut s, CORE, "kernel.pub.0"), Err(err::ENOENT));
    assert_eq!(set(&mut s, effective_caps(cap::ALL, Origin::System), "kernel.pub.0", &[7; 32]), Err(err::EROFS));
}

/// A badge that does the last step of a removal: what the app kept goes, counted.
struct Purged(u32);
impl crate::rmjob::World for Purged {
    fn mark(&mut self, _: &str) -> bool {
        true
    }
    fn unmark(&mut self) {}
    fn put(&mut self, _: &str, _: &[u8]) -> Result<(), isize> {
        Ok(())
    }
    fn remove(&mut self, _: &str, _: lichen_abi::apprec::Part) -> Result<(), isize> {
        Ok(())
    }
    fn purge(&mut self, _: &str) -> bool {
        self.0 += 1;
        true
    }
}

/// #892: only the right to change apps starts a removal, and who has it changes nothing else with it.
#[test]
fn an_app_is_removed_for_a_caller_with_the_right_and_for_nobody_else() {
    use lichen_abi::manifest::{effective_caps, Origin};
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    let ask = Request::AppRemove { id: "tetris" };
    let without = effective_caps(cap::ALL & !cap::UPDATE, Origin::System);
    for caps in [0, SD, effective_caps(cap::ALL, Origin::Sd), without] {
        assert_eq!(call(&mut s, caps, ask, |_| {}), Err(err::EPERM), "{caps:#x}");
        assert!(!s.host().removal.busy(), "{caps:#x}");
    }
    let updater = effective_caps(cap::UPDATE, Origin::System);
    for _ in 0..2 {
        assert_eq!(call(&mut s, updater, ask, |_| {}), Err(err::EINPROGRESS));
    }
    let gone = s.host().removal.record(err::ENOENT as i32, None, &mut [0; lichen_abi::apprec::MAX_LEN]);
    assert_eq!(gone, Some(crate::rmjob::Do::Remove(lichen_abi::apprec::Part::Elf)));
    let path = "/apps/tetris/app.elf";
    let removal = &mut s.host().removal;
    let last = removal.stepped(lichen_abi::svc::blk::Job::Remove, path, 0).unwrap();
    // gone is told once what the app kept is gone too
    let mut purged = Purged(0);
    let end = removal.act(last, &[0; lichen_abi::apprec::MAX_LEN], &mut purged);
    assert_eq!((end, purged.0), (Some(crate::rmjob::Do::Done { gone: true }), 1));
    call(&mut s, updater, ask, |r| assert_eq!(r, Reply::AppRemoved)).unwrap();
}

#[test]
fn revoke_needs_settings_write_reports_a_failed_save_and_lists_ids_only() {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    let key = crate::sigdomain::PublisherKey([9; 32]);
    let id = crate::apppkg::publisher_id(&key);
    let mut st = TrustStore::new();
    st.add(key).unwrap();
    s.save_publishers(&TrustStore::new(), &st).unwrap();
    s.host().job.restore(st);
    call(&mut s, SD, Request::Publishers { index: 0 }, |r| {
        assert_eq!(r, Reply::Publisher(lichen_abi::svc::pkginstall::Publisher { count: 1, id: Some(id) }))
    })
    .unwrap();
    assert_eq!(call(&mut s, SD, Request::PublisherRevoke { id }, |_| {}), Err(err::EPERM));
    s.host().nor.fail_in = Some(1);
    assert_eq!(call(&mut s, CORE, Request::PublisherRevoke { id }, |_| {}), Err(err::EIO));
    assert_eq!(s.host().job.store().count(), 1, "a failed save leaves the publisher trusted");
    call(&mut s, CORE, Request::PublisherRevoke { id }, |r| assert_eq!(r, Reply::PublisherRevoked)).unwrap();
    assert_eq!(call(&mut s, CORE, Request::PublisherRevoke { id }, |_| {}), Err(err::ENOENT));
    assert_eq!(s.host().job.store().count(), 0);
}

#[test]
fn saved_publishers_come_back_after_a_reboot_and_a_revoke_is_saved_too() {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let keys = [crate::sigdomain::PublisherKey([1; 32]), crate::sigdomain::PublisherKey([2; 32])];
    let mut st = TrustStore::new();
    for k in keys {
        st.add(k).unwrap();
    }
    {
        let mut s = svc(&mut ram);
        s.save_publishers(&TrustStore::new(), &st).unwrap();
        s.host().job.restore(st);
        let id = crate::apppkg::publisher_id(&keys[0]);
        call(&mut s, CORE, Request::PublisherRevoke { id }, |r| assert_eq!(r, Reply::PublisherRevoked)).unwrap();
    }
    // a new boot over the same flash
    let mut s = svc(&mut ram);
    let back = s.load_publishers();
    assert_eq!(back.keys().copied().collect::<Vec<_>>(), [keys[1]]);
}

/// L4 (review-864): a save writes only the slots that changed, and a store keeps its slots, so a flash that gives out part
/// way leaves the saved set as it was or as it will be.
#[test]
fn a_save_that_is_cut_leaves_the_old_or_the_new_set_never_a_mixture() {
    let (a, k, b) = (
        crate::sigdomain::PublisherKey([1; 32]),
        crate::sigdomain::PublisherKey([2; 32]),
        crate::sigdomain::PublisherKey([3; 32]),
    );
    let mut old = TrustStore::new();
    old.set_slot(0, a).unwrap();
    old.set_slot(2, b).unwrap();
    let mut new = old;
    new.set_slot(1, k).unwrap();
    for fail_at in 1..12 {
        let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
        {
            let mut s = svc(&mut ram);
            s.save_publishers(&TrustStore::new(), &old).unwrap();
            s.host().nor.fail_in = Some(fail_at);
            let _ = s.save_publishers(&old, &new);
        }
        let mut s = svc(&mut ram);
        let back = s.load_publishers();
        assert!(back == old || back == new, "cut at flash op {fail_at}: {:?}", back.keys().collect::<Vec<_>>());
    }
    // the slots keep their places across a reboot, so the next save is one slot again
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    s.save_publishers(&TrustStore::new(), &old).unwrap();
    assert!(s.load_publishers() == old);
}

// ---- notices of background apps (#880) ----

/// One call as process `pid` on connection `conn` holding `caps`.
fn call_as<H: Host>(s: &mut SystemSvc<H>, pid: u32, conn: u8, caps: u32, r: Request) -> Result<Option<Notice>, isize> {
    let mut buf = [0u8; MSG_MAX];
    let n = encode(&r, 9, &mut buf).unwrap();
    let c = ConnInfo { conn, client: 0, pid, badge: 0, caps };
    match s.call(id::SYSTEM, &c, &mut buf, n, Moved::NONE, false) {
        SvcOut::Reply { len, .. } => match decode::<Reply>(&buf[..len as usize]).unwrap().1.unwrap() {
            Reply::NotifySet => Ok(None),
            Reply::Notice(n) => Ok(Some(n)),
            other => panic!("{other:?}"),
        },
        SvcOut::Fail(e) => Err(e),
        SvcOut::Hold => panic!("held"),
    }
}

/// A background app from the card, and the shell (a flash app with SHELL).
const BG: u32 = effective_caps(cap::BACKGROUND, Origin::Sd);
const SHELL: u32 = effective_caps(cap::SHELL, Origin::System);

#[test]
fn a_background_app_leaves_a_count_and_only_the_shell_reads_it() {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    assert_eq!(call_as(&mut s, 7, 1, SHELL, Request::NotifyGet { index: 0 }), Err(err::ENOENT));
    assert_eq!(call_as(&mut s, 7, 1, BG, Request::NotifySet { count: 3 }), Ok(None));
    assert_eq!(call_as(&mut s, 5, 9, SHELL, Request::NotifyGet { index: 0 }), Ok(Some(Notice { pid: 7, count: 3 })));
    assert_eq!(call_as(&mut s, 5, 9, SHELL, Request::NotifyGet { index: 1 }), Err(err::ENOENT));
    // the count is the app's own, changed and cleared by it
    call_as(&mut s, 7, 1, BG, Request::NotifySet { count: 12 }).unwrap();
    assert_eq!(call_as(&mut s, 5, 9, SHELL, Request::NotifyGet { index: 0 }).unwrap().unwrap().count, 12);
    call_as(&mut s, 7, 1, BG, Request::NotifySet { count: 0 }).unwrap();
    assert_eq!(call_as(&mut s, 5, 9, SHELL, Request::NotifyGet { index: 0 }), Err(err::ENOENT));
}

#[test]
fn without_the_capability_nobody_sets_and_nobody_but_the_shell_reads() {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    // an app that never asked, a core app that is not the shell, an SD app given every cap it can hold
    for caps in [0, CORE, effective_caps(!cap::BACKGROUND, Origin::Sd)] {
        assert_eq!(call_as(&mut s, 7, 1, caps, Request::NotifySet { count: 1 }), Err(err::EPERM), "{caps:#x}");
    }
    call_as(&mut s, 7, 1, BG, Request::NotifySet { count: 1 }).unwrap();
    for caps in [0, BG, SD, CORE] {
        assert_eq!(call_as(&mut s, 8, 2, caps, Request::NotifyGet { index: 0 }), Err(err::EPERM), "{caps:#x}");
    }
    assert!(call_as(&mut s, 8, 2, SHELL, Request::NotifyGet { index: 0 }).is_ok());
}

#[test]
fn a_process_can_only_set_its_own_count_and_the_table_is_bounded() {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    // the pid is the connection's, there is no field to name another app's
    for p in 0..lichen_abi::svc::system::NOTICES_MAX as u32 {
        call_as(&mut s, 100 + p, p as u8, BG, Request::NotifySet { count: 1 + p as u16 }).unwrap();
    }
    assert_eq!(call_as(&mut s, 200, 20, BG, Request::NotifySet { count: 1 }), Err(err::ENOSPC));
    // a holder is never locked out of changing its own
    call_as(&mut s, 101, 1, BG, Request::NotifySet { count: 50 }).unwrap();
    let got: Vec<_> =
        (0..4).map(|i| call_as(&mut s, 5, 9, SHELL, Request::NotifyGet { index: i }).unwrap().unwrap()).collect();
    assert!(got.contains(&Notice { pid: 101, count: 50 }) && !got.iter().any(|n| n.pid == 200));
}

#[test]
fn a_notice_goes_with_the_connection_that_set_it() {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    call_as(&mut s, 7, 1, BG, Request::NotifySet { count: 4 }).unwrap();
    // another connection closing (a log client) leaves it
    s.closed(id::SYSTEM, &ConnInfo { conn: 2, client: 0, pid: 7, badge: 0, caps: BG });
    assert!(call_as(&mut s, 5, 9, SHELL, Request::NotifyGet { index: 0 }).is_ok());
    // the process ending closes its connection
    s.closed(id::SYSTEM, &ConnInfo { conn: 1, client: 0, pid: 7, badge: 0, caps: BG });
    assert_eq!(call_as(&mut s, 5, 9, SHELL, Request::NotifyGet { index: 0 }), Err(err::ENOENT));
}

#[test]
fn the_host_hears_whether_any_notice_is_left() {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    call_as(&mut s, 7, 1, BG, Request::NotifySet { count: 4 }).unwrap();
    assert!(s.host().unread);
    call_as(&mut s, 8, 2, BG, Request::NotifySet { count: 1 }).unwrap();
    call_as(&mut s, 7, 1, BG, Request::NotifySet { count: 0 }).unwrap();
    assert!(s.host().unread, "another still waits");
    s.closed(id::SYSTEM, &ConnInfo { conn: 2, client: 0, pid: 8, badge: 0, caps: BG });
    assert!(!s.host().unread, "the process that held the last one ended");
}

// ---- the notices' keeper (#953) ----

/// A process whose app is still starting.
const STARTING: u32 = 99;

/// ALERT_STATE as a process holding `caps`: `(clear, name)`.
fn alert(s: &mut SystemSvc<TestHost<'_>>, caps: u32, pid: u32, unread: bool) -> Result<(bool, String), isize> {
    let mut buf = [0u8; MSG_MAX];
    let n = encode(&Request::AlertState { pid, unread }, 9, &mut buf).unwrap();
    let c = ConnInfo { conn: 3, client: 0, pid: 4, badge: 0, caps };
    match s.call(id::SYSTEM, &c, &mut buf, n, Moved::NONE, false) {
        SvcOut::Reply { len, .. } => match decode::<Reply>(&buf[..len as usize]).unwrap().1.unwrap() {
            Reply::Alert { clear, name } => Ok((clear, name.into())),
            other => panic!("{other:?}"),
        },
        SvcOut::Fail(e) => Err(e),
        SvcOut::Hold => panic!("held"),
    }
}

#[test]
fn the_keeper_of_the_notices_learns_a_senders_name_from_the_kernel_and_whether_the_screen_is_free() {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    let keeper = effective_caps(cap::NOTICES, Origin::System);
    s.host().names = vec![(7, "lichen-meshcore")];
    assert_eq!(alert(&mut s, keeper, 7, false), Ok((false, "lichen-meshcore".into())), "something covers the screen");
    s.host().clear = true;
    assert_eq!(alert(&mut s, keeper, 0, false), Ok((true, String::new())));
    assert_eq!(alert(&mut s, keeper, 8, false), Ok((true, String::new())), "a process without a name");
    assert_eq!(alert(&mut s, keeper, STARTING, false), Err(err::EAGAIN));
    for caps in [0, BG, SHELL, effective_caps(cap::NOTICES, Origin::Sd)] {
        assert_eq!(alert(&mut s, caps, 7, true), Err(err::EPERM), "{caps:#x}");
    }
    assert!(!s.host().unread, "a refused caller moved nothing");
}

#[test]
fn the_led_waits_for_an_unread_notice_as_for_a_count() {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    let keeper = effective_caps(cap::NOTICES, Origin::System);
    alert(&mut s, keeper, 0, true).unwrap();
    assert!(s.host().unread);
    // a count that comes and goes with its app leaves the unread notice waiting: it outlives the app
    call_as(&mut s, 7, 1, BG, Request::NotifySet { count: 4 }).unwrap();
    s.closed(id::SYSTEM, &ConnInfo { conn: 1, client: 0, pid: 7, badge: 0, caps: BG });
    assert!(s.host().unread);
    call_as(&mut s, 7, 1, BG, Request::NotifySet { count: 4 }).unwrap();
    alert(&mut s, keeper, 0, false).unwrap();
    assert!(s.host().unread, "read, but the count still waits");
    call_as(&mut s, 7, 1, BG, Request::NotifySet { count: 0 }).unwrap();
    assert!(!s.host().unread);
}

/// The hub as the kernel has it, with the service itself behind the entry.
struct Direct<'a>(SystemSvc<TestHost<'a>>);

impl hub::Entry for Direct<'_> {
    fn call(&mut self, c: &ConnInfo, buf: &mut [u8; MSG_MAX], len: usize) -> SvcOut {
        self.0.call(id::SYSTEM, c, buf, len, Moved::NONE, false)
    }
    fn closed(&mut self, c: &ConnInfo) {
        self.0.closed(id::SYSTEM, c);
    }
}

#[derive(Default)]
struct Wire {
    bounce: Vec<[u8; MSG_MAX]>,
    answers: Vec<(usize, Answer)>,
}

impl Port for Wire {
    fn copy(&mut self, from: usize, to: usize, len: usize) {
        let b = self.bounce[from];
        self.bounce[to][..len].copy_from_slice(&b[..len]);
    }
    fn buf(&mut self, p: usize) -> &mut [u8; MSG_MAX] {
        &mut self.bounce[p]
    }
    fn answer(&mut self, p: usize, a: Answer) {
        self.answers.push((p, a));
    }
    fn signal(&mut self, _p: usize, _conn: u32) -> bool {
        true
    }
}

/// A background app at place 1 leaves a count through the router and the hub; `end` then ends it. True when the
/// count and the word to the kernel are gone.
fn notice_gone_after(end: impl FnOnce(&mut Router<4>, u32, &mut hub::Shell<Direct<'_>>, &mut Wire)) -> bool {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut hub = hub::Shell(Direct(svc(&mut ram)));
    let mut r: Router<4> = Router::new();
    let mut w = Wire { bounce: vec![[0; MSG_MAX]; 4], answers: Vec::new() };
    let who = Caller { pid: 7, caps: BG, services: 1 << id::SYSTEM, ..Caller::default() };
    r.request(1, who, Req::Connect { service: id::SYSTEM, badge: 0 }, &mut hub, &mut w);
    let conn = w.answers.pop().expect("answered").1.a0 as u32;
    let len = encode(&Request::NotifySet { count: 4 }, 9, &mut w.bounce[1]).unwrap() as u32;
    let call = Some(Rx { cap: 64, ..Rx::default() });
    r.request(1, who, Req::Send { id: conn, len, moved: Moved::NONE, call }, &mut hub, &mut w);
    assert!(hub.0 .0.host().unread, "the count is held");
    end(&mut r, conn, &mut hub, &mut w);
    let held = call_as(&mut hub.0 .0, 5, 9, SHELL, Request::NotifyGet { index: 0 });
    held == Err(err::ENOENT) && !hub.0 .0.host().unread
}

#[test]
fn a_notice_goes_through_the_hub_when_its_process_exits_or_faults() {
    // exit: the handle table is released and the router hears the disconnect
    assert!(notice_gone_after(|r, conn, hub, w| r.disconnect(conn, hub, w)));
    // fault or kill: the router hears the process ended, then the disconnect of its handles
    assert!(notice_gone_after(|r, conn, hub, w| {
        r.ended(1, hub, w);
        r.disconnect(conn, hub, w);
    }));
}

#[test]
fn only_the_shells_question_about_the_screen_counts_as_the_shells() {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    for (caps, shell) in [(0, false), (BG, false), (SHELL, true)] {
        let mut buf = [0u8; MSG_MAX];
        let n = encode(&Request::ScreenState, 9, &mut buf).unwrap();
        let c = ConnInfo { conn: 1, client: 0, pid: 7, badge: 0, caps };
        assert!(matches!(s.call(id::SYSTEM, &c, &mut buf, n, Moved::NONE, false), SvcOut::Reply { .. }));
        assert_eq!(s.host().asked_as_shell, Some(shell), "{caps:#x}");
    }
}

#[test]
fn a_notice_is_never_oneway_and_never_carries_a_handle() {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    let mut buf = [0u8; MSG_MAX];
    let n = encode(&Request::NotifySet { count: 1 }, 9, &mut buf).unwrap();
    let c = ConnInfo { conn: 1, client: 0, pid: 7, badge: 0, caps: BG };
    assert_eq!(s.call(id::SYSTEM, &c, &mut buf, n, Moved::NONE, true), SvcOut::Fail(err::ENOTSUP));
    assert!(call_as(&mut s, 5, 9, SHELL, Request::NotifyGet { index: 0 }).is_err());
}

#[test]
fn the_radio_switches_take_0_and_1_from_a_settings_writer_only() {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    assert_eq!(s.radio_switches(), (crate::radios::Switches::FRESH, RadioRead::Saved));
    for key in RADIO_SWITCHES {
        assert_eq!(set(&mut s, SD, key, b"0"), Err(err::EPERM), "{key}");
        // empty would delete the key, and a deleted switch is on again
        for bad in [&b""[..], b"2", b"on"] {
            assert_eq!(set(&mut s, CORE, key, bad), Err(err::EINVAL), "{key}");
        }
    }
    assert!(s.host().changed.is_empty(), "a refused value reaches no consumer");
    s.host().now += SET_WINDOW_MS;
    set(&mut s, CORE, "radio.wifi", b"0").unwrap();
    set(&mut s, CORE, "radio.airplane", b"1").unwrap();
    assert_eq!(get(&mut s, 0, "radio.airplane"), Ok(b"1".to_vec()), "an app may read the state");
    assert_eq!(s.host().changed.len(), 2);
}

#[test]
fn the_saved_switches_are_there_at_the_next_boot() {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    {
        let mut s = svc(&mut ram);
        set(&mut s, CORE, "radio.wifi", b"0").unwrap();
    }
    let (sw, _) = svc(&mut ram).radio_switches();
    assert_eq!((sw.airplane(), sw.wifi(), sw.lora()), (false, false, true));
}

/// Wi-Fi off saved in sector 0 and both radios off in the end: the records and headers the damage tests flip.
fn switched_off() -> Vec<u8> {
    let mut ram = vec![0xFFu8; 2 * crate::nor::SECTOR];
    let mut s = svc(&mut ram);
    set(&mut s, CORE, "radio.wifi", b"0").unwrap();
    set(&mut s, CORE, "radio.airplane", b"0").unwrap();
    ram
}

fn at(ram: &[u8], what: &[u8]) -> usize {
    ram.windows(what.len()).position(|w| w == what).unwrap()
}

#[test]
fn a_damaged_store_is_airplane_mode_saved_until_the_owner_says_otherwise() {
    // the last record, an earlier one, the header of a newer sector, and the magic of the only one (#955)
    let flips: [fn(&[u8]) -> usize; 4] =
        [|r| at(r, b"radio.airplane"), |r| at(r, b"radio.wifi"), |_| crate::nor::SECTOR + 4, |r| at(r, b"LSET")];
    for (i, flip) in flips.iter().enumerate() {
        let mut ram = switched_off();
        if i == 2 {
            let mut newer = settings::header_for_test(9);
            newer[4] ^= 1;
            ram[crate::nor::SECTOR..][..newer.len()].copy_from_slice(&newer);
        } else {
            let at = flip(&ram);
            ram[at] ^= 1;
        }
        {
            let (sw, how) = svc(&mut ram).radio_switches();
            assert_eq!((sw.airplane(), sw.wifi(), sw.lora()), (true, false, false), "{i}");
            assert_eq!(how, RadioRead::Repaired, "{i}");
        }
        let mut s = svc(&mut ram);
        assert_eq!(get(&mut s, 0, "radio.airplane"), Ok(b"1".to_vec()), "{i}: what Settings shows");
        assert_eq!(s.radio_switches().1, RadioRead::Saved, "{i}: repaired once");
        set(&mut s, CORE, "radio.airplane", b"0").unwrap();
        let (sw, how) = svc(&mut ram).radio_switches();
        assert_eq!((sw.airplane(), how), (false, RadioRead::Saved), "{i}: the owner's choice holds");
    }
}

#[test]
fn one_bad_read_neither_switches_a_radio_off_nor_writes() {
    let saved = switched_off();
    for nth in 1..40 {
        let mut ram = saved.clone();
        let mut s = svc(&mut ram);
        s.host().nor.flip_in = Some(nth);
        let (sw, how) = s.radio_switches();
        assert_eq!((sw.airplane(), sw.wifi(), sw.lora(), how), (false, false, true, RadioRead::Saved), "read {nth}");
        assert_eq!(ram, saved, "read {nth}");
    }
}

#[test]
fn a_cut_compaction_is_no_damage() {
    let mut ram = switched_off();
    // records landed in the other sector, its header did not
    let n = crate::nor::SECTOR;
    ram.copy_within(16..48, n + 16);
    let (sw, how) = svc(&mut ram).radio_switches();
    assert_eq!((sw.airplane(), sw.wifi(), how), (false, false, RadioRead::Saved));
}

#[test]
fn a_store_that_does_not_read_is_off_without_a_write_and_is_read_again() {
    let saved = switched_off();
    let mut ram = saved.clone();
    let mut s = svc(&mut ram);
    s.host().nor.unreadable = true;
    let (sw, how) = s.radio_switches();
    assert_eq!((sw.airplane(), sw.wifi(), sw.lora(), how), (true, false, false, RadioRead::Failed));
    s.host().nor.unreadable = false;
    let (sw, how) = s.radio_switches();
    assert_eq!((sw.airplane(), sw.wifi(), sw.lora(), how), (false, false, true, RadioRead::Saved));
    assert_eq!(ram, saved, "nothing was saved over it");
}

/// A bad read in a key compare is under no CRC: the key would read as never set, or as an older value (#952).
#[test]
fn no_single_bad_read_of_a_boot_turns_a_radio_on() {
    let mut saved = switched_off();
    set(&mut svc(&mut saved), CORE, "radio.airplane", b"1").unwrap();
    let reads = {
        let mut ram = saved.clone();
        let mut s = svc(&mut ram);
        assert!(s.radio_switches().0.airplane());
        s.host().nor.reads
    };
    for (nth, end) in (1..=reads).flat_map(|n| [(n, false), (n, true)]) {
        let mut ram = saved.clone();
        let mut s = svc(&mut ram);
        (s.host().nor.flip_in, s.host().nor.flip_end) = (Some(nth), end);
        let (sw, how) = s.radio_switches();
        assert_eq!((sw.airplane(), how), (true, RadioRead::Saved), "read {nth} {end}");
        assert_eq!(ram, saved, "read {nth} {end}");
    }
}

#[test]
fn a_repair_of_two_bad_headers_holds_and_foreign_sectors_are_a_fresh_badge() {
    let mut ram = switched_off();
    for sector in 0..2 {
        let mut h = settings::header_for_test(sector as u32);
        h[5] ^= 1;
        ram[sector * crate::nor::SECTOR..][..h.len()].copy_from_slice(&h);
    }
    assert_eq!(svc(&mut ram).radio_switches().1, RadioRead::Repaired);
    set(&mut svc(&mut ram), CORE, "radio.airplane", b"0").unwrap();
    let (sw, how) = svc(&mut ram).radio_switches();
    assert_eq!((sw.airplane(), how), (false, RadioRead::Saved), "the owner's choice holds");

    let mut foreign = vec![0x5Au8; 2 * crate::nor::SECTOR];
    let before = foreign.clone();
    assert_eq!(svc(&mut foreign).radio_switches(), (crate::radios::Switches::FRESH, RadioRead::Saved));
    assert_eq!(foreign, before);
}

#[test]
fn a_repair_that_could_not_be_saved_goes_in_before_any_later_set() {
    let mut ram = switched_off();
    let flip = at(&ram, b"radio.airplane");
    ram[flip] ^= 1;
    let mut s = svc(&mut ram);
    s.host().nor.fail_in = Some(1);
    let (sw, how) = s.radio_switches();
    assert_eq!((sw.airplane(), how), (true, RadioRead::Unsaved));
    // the flash still refuses: the SET fails with it, and the damage is not cleaned away
    s.host().nor.fail_in = Some(1);
    assert_eq!(set(&mut s, CORE, "ui.theme", b"light"), Err(err::EIO));
    set(&mut s, CORE, "ui.theme", b"light").unwrap();
    assert_eq!(get(&mut s, 0, "radio.airplane"), Ok(b"1".to_vec()));
    let (sw, how) = svc(&mut ram).radio_switches();
    assert_eq!((sw.airplane(), how), (true, RadioRead::Saved));
}

#[test]
fn an_unsaved_repair_is_tried_again_ever_slower_and_a_failed_read_each_second() {
    let mut ms = 0;
    for want in [1000, 2000, 4000, 8000, 16000, 32000, 60000, 60000] {
        ms = RadioRead::Unsaved.retry_ms(ms);
        assert_eq!(ms, want);
    }
    assert_eq!(RadioRead::Failed.retry_ms(ms), 1000);
    assert_eq!((RadioRead::Saved.retry_ms(ms), RadioRead::Repaired.retry_ms(ms)), (0, 0));
}
