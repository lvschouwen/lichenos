//! The Battery and About pages: what they say with and without readings, and that the list opens them.
use lichen_sdk::system::{C6Status, Health, Info, Label, LinkState};
use lichen_status::info::{lines, InfoScreen, Kind, APPS_VERSION};
use lichen_status::platform::Snapshot;
use lichen_status::rows::{ABOUT_ROW, BATTERY_ROW};
use lichen_status::{Page, SdkPlatform, Status};
use lichen_ui::{Key, Surface};

fn text(kind: Kind, s: &Snapshot) -> Vec<String> {
    lines(kind, s).iter().map(|l| l.as_str().to_string()).filter(|l| !l.is_empty()).collect()
}

fn health(mv: u16) -> Health {
    Health { internal_free: 0, psram_free: 0, procs: 0, faults: 0, temp_mc: 0, battery_mv: mv, storage_degraded: false }
}

#[test]
fn without_a_gauge_the_battery_page_says_so_and_points_at_the_red_lights() {
    for snap in [Snapshot::default(), Snapshot { health: Some(health(0)), ..Snapshot::default() }] {
        let t = text(Kind::Battery, &snap);
        assert!(t[0].contains("no battery gauge"), "{t:?}");
        assert!(t.iter().any(|l| l.contains("red lights")), "{t:?}");
        assert!(t.iter().any(|l| l.contains("blinks while it charges")), "{t:?}");
    }
}

#[test]
fn with_a_reading_the_battery_page_shows_the_level() {
    let t = text(Kind::Battery, &Snapshot { health: Some(health(3750)), ..Snapshot::default() });
    assert_eq!(t[0], "Level 50% (3750 mV)");
    assert!(!t.iter().any(|l| l.contains("no battery gauge")));
}

#[test]
fn about_names_the_build_the_kernel_the_radio_chip_and_the_apps() {
    let info = Info {
        build: Label::new("fw-abc1234"),
        abi: 2,
        uptime_us: 0,
        cpu_mhz: 360,
        psram_bytes: 0,
        flash_bytes: 0,
        slot: 1,
    };
    let c6 = C6Status { state: LinkState::Up, fw: Label::new("c6-0.9"), resets: 0 };
    let t = text(Kind::About, &Snapshot { info: Some(info), c6: Some(c6), ..Snapshot::default() });
    assert!(t.iter().any(|l| l == "Build fw-abc1234"), "{t:?}");
    assert!(t.iter().any(|l| l == "Kernel: ABI 2, slot B"), "{t:?}");
    assert!(t.iter().any(|l| l == "Radio chip firmware: c6-0.9"), "{t:?}");
    assert!(t.iter().any(|l| *l == format!("Core apps: version {APPS_VERSION}")), "{t:?}");
    let none = text(Kind::About, &Snapshot::default());
    assert!(none.iter().any(|l| l == "Build: unavailable") && none.iter().any(|l| l == "Kernel: unavailable"));
}

#[test]
fn a_page_draws_and_back_leaves_it() {
    let mut px = vec![0u16; 720 * 720];
    let mut p = InfoScreen::new(Kind::About);
    let snap = Snapshot::default();
    let mut s = Surface::new_panel(&mut px, 720, 720).unwrap();
    assert!(p.frame(&mut s, None, &snap).0.is_some());
    assert!(p.frame(&mut s, Some(Key::Back), &snap).1);
}

#[test]
fn the_list_opens_battery_and_about_from_their_rows() {
    let os = lichen_sdk::mock::MockOs::new();
    let mut status = Status::new(SdkPlatform::connect(&os));
    let mut px = vec![0u16; 720 * 720];
    let mut frame = |k: Option<Key>, st: &mut Status<_>| {
        let mut s = Surface::new_panel(&mut px, 720, 720).unwrap();
        st.frame(&mut s, k);
    };
    frame(None, &mut status);
    for _ in 0..BATTERY_ROW {
        frame(Some(Key::Down), &mut status);
    }
    frame(Some(Key::Enter), &mut status);
    assert_eq!(status.take_page(), Some(Page::Battery));
    for _ in BATTERY_ROW..ABOUT_ROW {
        frame(Some(Key::Down), &mut status);
    }
    frame(Some(Key::Enter), &mut status);
    assert_eq!(status.take_page(), Some(Page::About));
}
