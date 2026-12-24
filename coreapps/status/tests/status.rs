//! Status over a scripted platform and over the SDK's mock kernel.
use lichen_home::present::render_with;
use lichen_sdk::abi::msg::{self, Payload};
use lichen_sdk::abi::svc::fs::{self, Card};
use lichen_sdk::abi::svc::id;
use lichen_sdk::abi::svc::system::{self, Health, Net, Radio, SysInfo};
use lichen_sdk::mock::{Answer, MockOs};
use lichen_sdk::system::{C6Status, Label, LinkState, RadioState, WifiState};
use lichen_status::rows::{self, COUNT, LABELS};
use lichen_status::{Platform, SdkPlatform, Snapshot, Status, Storage};
use lichen_ui::Key;

const N: usize = 720;

fn reply<'a, P: Payload<'a>>(h: &msg::Header, p: &P) -> Answer {
    let mut out = [0u8; msg::MSG_MAX];
    let n = msg::encode_at(p, h.version, h.txn, &mut out).unwrap();
    out[..n].to_vec().into()
}

fn error(h: &msg::Header, code: isize) -> Answer {
    let mut out = [0u8; msg::MSG_MAX];
    let h = msg::Header { kind: msg::Kind::Request, ..*h };
    let n = msg::encode_error(&h, code, &mut out).unwrap();
    out[..n].to_vec().into()
}

fn text(s: &Snapshot) -> Vec<(String, String)> {
    (0..COUNT).map(|i| (LABELS[i].to_string(), rows::value(i, s).as_str().to_string())).collect()
}

fn find<'a>(rows: &'a [(String, String)], label: &str) -> &'a str {
    &rows.iter().find(|(l, _)| l == label).unwrap().1
}

#[test]
fn an_empty_snapshot_reads_unavailable_everywhere() {
    for (label, v) in text(&Snapshot::default()) {
        if label == "Power" {
            assert_eq!(v, "Restart or power off", "the row that opens the Power screen is no reading");
            continue;
        }
        if label == "About" {
            assert_eq!(v, "Build and versions", "the row that opens the About page is no reading");
            continue;
        }
        assert_eq!(v, "unavailable", "{label}");
    }
}

fn serve_system(os: &MockOs) {
    os.serve(id::SYSTEM, |_, bytes| {
        let (h, req) = msg::decode::<system::Request>(bytes).unwrap();
        match req.unwrap() {
            system::Request::SysInfo => reply(
                &h,
                &system::Reply::SysInfo(SysInfo {
                    build: "fw-abc1234",
                    abi: 1,
                    uptime_us: 3_725_000_000,
                    cpu_mhz: 360,
                    psram_bytes: 32 << 20,
                    flash_bytes: 16 << 20,
                    slot: 1,
                }),
            ),
            system::Request::Health => reply(
                &h,
                &system::Reply::Health(Health {
                    internal_free: 0,
                    psram_free: 20 << 20,
                    procs: 3,
                    faults: 1,
                    temp_mc: 42_500,
                    battery_mv: 3750,
                    storage_degraded: false,
                }),
            ),
            system::Request::TimeGet => reply(
                &h,
                &system::Reply::Time(system::TimeInfo {
                    state: system::ClockState::Estimated,
                    source: system::TimeSource::Manual,
                    utc_us: 1_796_997_780_000_000,
                    uncertainty_us: 1_000_000,
                }),
            ),
            system::Request::C6Status => {
                reply(&h, &system::Reply::C6(system::C6 { state: LinkState::Up, fw: "c6-1", resets: 2 }))
            }
            system::Request::NetStatus => {
                reply(&h, &system::Reply::Net(Net { wifi: WifiState::Connected, rssi: -61, has_ip: true }))
            }
            system::Request::RadioStatus => {
                reply(&h, &system::Reply::Radio(Radio { lora: RadioState::Rx, freq_khz: 869_525, airplane: false }))
            }
            system::Request::UpdaterStatus => reply(
                &h,
                &system::Reply::UpdaterStatus(lichen_sdk::abi::svc::updater::Status {
                    phase: lichen_sdk::abi::svc::updater::Phase::Writing,
                    slot: 1,
                    version: 7,
                    running: lichen_sdk::abi::svc::updater::SlotState::Trial,
                    other: lichen_sdk::abi::svc::updater::SlotState::Empty,
                    preferred: 1,
                    c6_fw: 0,
                    progress: 420,
                    reason: "",
                }),
            ),
            // the old update op has no server: ENOTSUP
            _ => error(&h, lichen_sdk::abi::err::ENOTSUP),
        }
    });
}

#[test]
fn the_sdk_platform_reads_what_answers_and_shows_the_rest_unavailable() {
    let os = MockOs::new();
    serve_system(&os);
    os.serve(id::FS, |_, bytes| {
        let (h, _) = msg::decode::<fs::Request>(bytes).unwrap();
        reply(&h, &fs::Reply::Card(Card { present: true, mounted: true, read_only: false, capacity: 8 << 30 }))
    });
    let snap = SdkPlatform::connect(&os).snapshot();
    let t = text(&snap);
    assert_eq!(find(&t, "Build"), "fw-abc1234");
    assert_eq!(find(&t, "Uptime"), "1 h 2 min");
    assert_eq!(find(&t, "CPU"), "360 MHz");
    assert_eq!(find(&t, "PSRAM free"), "20 of 32 MiB");
    assert_eq!(find(&t, "Boot slot"), "B, on trial");
    assert_eq!(find(&t, "Clock"), "2026-12-11 14:03 UTC, set by hand");
    assert_eq!(find(&t, "Temperature"), "42.5 C");
    assert_eq!(find(&t, "Battery"), "50% (3750 mV)");
    assert_eq!(find(&t, "C6 radio chip"), "up, c6-1, 2 resets");
    assert_eq!(find(&t, "Wi-Fi"), "connected, -61 dBm");
    assert_eq!(find(&t, "LoRa"), "receiving, 869.525 MHz");
    assert_eq!(find(&t, "Updates"), "writing, 42%");
    assert_eq!(find(&t, "SD card"), "ready, 8192 MiB");
}

#[test]
fn with_no_service_connected_the_screen_still_draws_and_scrolls() {
    let os = MockOs::new();
    let mut status = Status::new(SdkPlatform::connect(&os));
    let mut px = vec![0xDEADu16; N * N];
    let r = render_with(&mut px, N as u16, N as u16, |s| status.frame(s, None).damage).expect("first frame");
    assert_eq!((r.w, r.h), (N as u16, N as u16));
    assert!(px.iter().all(|&p| p != 0xDEAD));
    assert_eq!(
        render_with(&mut px, N as u16, N as u16, |s| status.frame(s, None).damage),
        None,
        "unchanged: no damage"
    );
    let mut back = false;
    for k in [Key::Down, Key::Down, Key::Up, Key::Back] {
        render_with(&mut px, N as u16, N as u16, |s| {
            let o = status.frame(s, Some(k));
            back = o.back;
            o.damage
        });
    }
    assert!(back, "Back is reported to the app loop");
}

#[test]
fn storage_states_and_a_changed_value_damages_only_its_row() {
    let mut snap = Snapshot { storage: Some(Storage::Missing), ..Snapshot::default() };
    assert_eq!(find(&text(&snap), "SD card"), "no card");
    snap.storage = Some(Storage::Unreadable);
    assert_eq!(find(&text(&snap), "SD card"), "not readable");

    struct Tick(u32);
    impl Platform for Tick {
        fn snapshot(&mut self) -> Snapshot {
            self.0 += 1;
            Snapshot {
                health: Some(Health {
                    internal_free: 0,
                    psram_free: 0,
                    procs: self.0 as u16,
                    faults: 0,
                    temp_mc: 0,
                    battery_mv: 0,
                    storage_degraded: false,
                }),
                ..Snapshot::default()
            }
        }
    }
    let mut status = Status::new(Tick(0));
    let mut px = vec![0u16; N * N];
    render_with(&mut px, N as u16, N as u16, |s| status.frame(s, None).damage).unwrap();
    status.refresh();
    let r = render_with(&mut px, N as u16, N as u16, |s| status.frame(s, None).damage).expect("a figure changed");
    assert!((r.h as usize) < N / 4, "only the changed row repaints: {r:?}");
}

/// #984: the link of a chip on its recovery image is up, but "up" would be wrong: the rows say what is missing, and a line
/// says what to do about it.
#[test]
fn a_radio_chip_on_its_recovery_image_is_said_in_plain_words() {
    struct Chip(LinkState, &'static str);
    impl Platform for Chip {
        fn snapshot(&mut self) -> Snapshot {
            let c6 = C6Status { state: self.0, fw: Label::new(self.1), resets: 0 };
            let net = Net { wifi: WifiState::Off, rssi: 0, has_ip: false };
            let radio = Radio { lora: RadioState::Off, freq_khz: 0, airplane: false };
            Snapshot { c6: Some(c6), net: Some(net), radio: Some(radio), ..Snapshot::default() }
        }
    }
    let draw = |c: Chip| {
        let mut px = vec![0u16; N * N];
        let mut s = Status::new(c);
        // upright, not in the panel's order: a slice of rows is then the line over the hint
        s.frame(&mut lichen_ui::Surface::new(&mut px, N as u32, N as u32, N).unwrap(), None);
        px[(N - 90) * N..(N - 64) * N].to_vec()
    };
    let rows = |mut c: Chip| {
        let t = text(&c.snapshot());
        ["C6 radio chip", "Wi-Fi", "LoRa"].map(|l| find(&t, l).to_string())
    };
    let recovery = || Chip(LinkState::Fault, system::C6_RECOVERY);
    assert_eq!(rows(recovery()), ["recovery only, no Wi-Fi or LoRa", "not available", "not available"]);
    assert_eq!(rows(Chip(LinkState::Fault, "")), ["fault", "off", "off"]);
    assert_ne!(draw(recovery()), draw(Chip(LinkState::Up, "")), "the line says what to do");
    // each case has its own advice, because only one thing helps in each
    let held = || Chip(LinkState::Fault, system::C6_RECOVERY_HELD);
    let spent = || Chip(LinkState::Fault, system::C6_RECOVERY_SPENT);
    assert_eq!(rows(held()), ["stopped, no Wi-Fi or LoRa", "not available", "not available"]);
    assert_eq!(rows(spent()), ["recovery only, no Wi-Fi or LoRa", "not available", "not available"]);
    assert!(draw(held()) != draw(recovery()) && draw(spent()) != draw(recovery()) && draw(held()) != draw(spent()));
    assert_eq!(draw(Chip(LinkState::Fault, "")), draw(Chip(LinkState::Up, "")), "no line without a reason");
}

#[test]
fn a_degraded_storage_service_is_said_plainly() {
    let mut snap = Snapshot::default();
    assert_eq!(find(&text(&snap), "Storage service"), "unavailable");
    let h = Health {
        internal_free: 0,
        psram_free: 0,
        procs: 1,
        faults: 0,
        temp_mc: 0,
        battery_mv: 0,
        storage_degraded: false,
    };
    snap.health = Some(h);
    assert_eq!(find(&text(&snap), "Storage service"), "ok");
    snap.health = Some(Health { storage_degraded: true, ..h });
    assert_eq!(find(&text(&snap), "Storage service"), "failed, the OS runs without storage");
}

#[test]
fn uptime_wording() {
    let mut l = lichen_home::home::Line::new();
    rows::uptime(&mut l, 95_000_000).unwrap();
    assert_eq!(l.as_str(), "1 min 35 s");
    let mut l = lichen_home::home::Line::new();
    rows::uptime(&mut l, 90_000 * 1_000_000).unwrap();
    assert_eq!(l.as_str(), "1 d 1 h 0 min");
}

#[test]
fn an_unset_clock_says_what_the_time_sync_is_waiting_for() {
    use lichen_sdk::abi::svc::system::{ClockState, SyncInfo, SyncOutcome, TimeInfo, TimeSource};
    use lichen_sdk::system::WallTime;
    let unset = WallTime::from_info(TimeInfo {
        state: ClockState::Unknown,
        source: TimeSource::None,
        utc_us: 0,
        uncertainty_us: u64::MAX,
    });
    for (o, words) in [
        (SyncOutcome::None, "not set"),
        (SyncOutcome::NoNetwork, "not set: waiting for the network"),
        (SyncOutcome::Failed, "not set: no time server answered"),
        (SyncOutcome::Kod, "not set: the time server refused"),
    ] {
        let snap = Snapshot { time: Some(unset), sync: Some(SyncInfo { outcome: o, age_s: 3 }), ..Snapshot::default() };
        assert_eq!(find(&text(&snap), "Clock"), words);
    }
    let set = WallTime::from_info(TimeInfo {
        state: ClockState::Estimated,
        source: TimeSource::Network,
        utc_us: 1_800_000_000_000_000,
        uncertainty_us: 40_000,
    });
    let snap = Snapshot { time: Some(set), ..Snapshot::default() };
    assert!(find(&text(&snap), "Clock").ends_with("UTC, from the network"));
}

#[test]
fn the_address_comes_from_the_net_service_not_the_kernels_stale_flag() {
    use lichen_sdk::abi::svc::net as nw;
    for (v4, v6, want) in [
        (true, false, "connected, -61 dBm"),
        (false, true, "connected, -61 dBm"),
        (false, false, "linked, no address yet, -61 dBm"),
    ] {
        let os = MockOs::new();
        os.serve(id::SYSTEM, |_, bytes| {
            let (h, req) = msg::decode::<system::Request>(bytes).unwrap();
            match req.unwrap() {
                // what the kernel says today: the station is up and it knows no address
                system::Request::NetStatus => {
                    reply(&h, &system::Reply::Net(Net { wifi: WifiState::Connected, rssi: -61, has_ip: false }))
                }
                _ => error(&h, lichen_sdk::abi::err::ENOSYS),
            }
        });
        os.serve(id::NET, move |_, bytes| {
            let (h, _) = msg::decode::<nw::Request>(bytes).unwrap();
            reply(&h, &nw::Reply::Info { link_up: true, has_v4: v4, has_v6: v6 })
        });
        let snap = SdkPlatform::connect(&os).snapshot();
        assert_eq!(find(&text(&snap), "Wi-Fi"), want, "v4 {v4} v6 {v6}");
    }
}
