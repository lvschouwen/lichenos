//! The settings model and screen over the in-memory store, and the system store over the SDK's mock kernel.
use lichen_home::present::render_with;
use lichen_sdk::abi::msg::{self, Payload};
use lichen_sdk::abi::svc::id;
use lichen_sdk::abi::svc::{sensor, system};
use lichen_sdk::mock::{Answer, MockOs};
use lichen_settings::model::{offset_mc, step, ChangeError, Dir, Kind};
use lichen_settings::screen::value_text;
use lichen_settings::{MemStore, Settings, SettingsScreen, Store, StoreError, SystemStore, DEFS};
use lichen_ui::Key;

const N: usize = 720;
const BRIGHTNESS: usize = 0;
const TIMEOUT: usize = 1;
const KBD: usize = 2;
const VOLUME: usize = 3;
const AIRPLANE: usize = 4;
const WIFI: usize = 5;
const LORA: usize = 6;
const BLUETOOTH: usize = 7;

fn get(s: &mut impl Store, key: &str) -> Option<String> {
    let mut b = [0u8; 160];
    s.get(key, &mut b).ok().map(|n| String::from_utf8(b[..n].to_vec()).unwrap())
}

#[test]
fn the_volume_goes_in_tens_from_half_to_silence_and_is_stored_as_the_audio_service_reads_it() {
    assert_eq!((DEFS[VOLUME].key, DEFS[VOLUME].default), ("audio.volume", 50));
    assert!(lichen_abi_public("audio.volume"));
    let mut s = Settings::new(MemStore::new());
    assert_eq!(s.change(VOLUME, Dir::Up, false), Ok(60));
    assert_eq!(get(s.store(), "audio.volume").as_deref(), Some("60"));
    for want in [50, 40, 30, 20, 10, 0, 0] {
        assert_eq!(s.change(VOLUME, Dir::Down, false), Ok(want));
    }
    assert_eq!(get(s.store(), "audio.volume").as_deref(), Some("0"));
}

#[test]
fn an_empty_store_gives_the_defaults_and_is_available() {
    let s = Settings::new(MemStore::new());
    assert!(s.available());
    for (i, d) in DEFS.iter().enumerate() {
        assert_eq!(s.value(i), d.default, "{}", d.key);
    }
}

#[test]
fn a_change_is_stored_as_decimal_text_read_back_and_survives_a_reload() {
    let mut s = Settings::new(MemStore::new());
    assert_eq!(s.change(BRIGHTNESS, Dir::Down, false), Ok(70));
    assert_eq!(get(s.store(), "display.brightness").as_deref(), Some("70"));
    assert_eq!(s.change(KBD, Dir::Up, false), Ok(1));
    s.reload();
    assert_eq!((s.value(BRIGHTNESS), s.value(KBD)), (70, 1));
}

#[test]
fn values_clamp_with_the_arrows_and_wrap_with_enter() {
    let p = Kind::Percent { step: 10 };
    assert_eq!(step(p, 100, Dir::Up, false), 100);
    assert_eq!(step(p, 100, Dir::Up, true), 0);
    assert_eq!(step(p, 0, Dir::Down, false), 0);
    assert_eq!(step(p, 0, Dir::Down, true), 100);
    assert_eq!(step(p, 77, Dir::Up, false), 80, "a value off the grid snaps first");
    let t = DEFS[TIMEOUT].kind;
    assert_eq!(step(t, 300, Dir::Up, false), 0, "never is the last choice");
    assert_eq!(step(t, 0, Dir::Up, true), 15);
    assert_eq!(step(t, 15, Dir::Down, false), 15);
    assert_eq!(step(t, 7, Dir::Up, false), 30, "a value that is no choice starts from the first");
}

#[test]
fn a_stored_value_the_kind_cannot_hold_is_the_default() {
    let mut m = MemStore::new();
    m.set("display.brightness", b"250").unwrap();
    m.set("display.timeout", b"45").unwrap();
    m.set("input.kbd_backlight", b"junk").unwrap();
    m.set("audio.volume", b"101").unwrap();
    let s = Settings::new(m);
    assert_eq!((s.value(BRIGHTNESS), s.value(TIMEOUT), s.value(KBD), s.value(VOLUME)), (80, 60, 0, 50));
}

#[test]
fn read_only_rows_refuse_and_nothing_is_written() {
    let mut s = Settings::new(MemStore::new());
    assert_eq!(s.change(BLUETOOTH, Dir::Up, true), Err(ChangeError::ReadOnly));
    assert_eq!(s.store().sets, 0);
}

#[test]
fn a_store_that_goes_away_keeps_the_shown_value_and_says_so() {
    let mut s = Settings::new(MemStore::new());
    s.store().fail = Some(StoreError::Unavailable);
    assert_eq!(s.change(BRIGHTNESS, Dir::Down, false), Err(ChangeError::Store(StoreError::Unavailable)));
    assert_eq!(s.value(BRIGHTNESS), 80);
    assert!(!s.available());
    s.reload();
    assert!(!s.available(), "still gone");
    s.store().fail = None;
    s.reload();
    assert!(s.available());
}

#[test]
fn a_denied_write_is_not_an_unavailable_store() {
    let mut s = Settings::new(MemStore::new());
    s.store().fail = Some(StoreError::Denied);
    assert_eq!(s.change(0, Dir::Down, false), Err(ChangeError::Store(StoreError::Denied)));
    assert!(s.available());
}

fn px() -> Vec<u16> {
    vec![0xDEAD; N * N]
}
fn draw(sc: &mut SettingsScreen<MemStore>, px: &mut [u16], key: Option<Key>) -> (bool, bool) {
    let mut back = false;
    let d = render_with(px, N as u16, N as u16, |s| {
        let o = sc.frame(s, key);
        back = o.back;
        o.damage
    });
    (d.is_some(), back)
}

#[test]
fn the_screen_draws_whole_first_then_keys_change_values_and_repaint() {
    let mut sc = SettingsScreen::new(Settings::new(MemStore::new()));
    let mut p = px();
    assert!(draw(&mut sc, &mut p, None).0);
    assert!(p.iter().all(|&c| c != 0xDEAD));
    assert!(!draw(&mut sc, &mut p, None).0, "unchanged: nothing repaints");
    assert!(draw(&mut sc, &mut p, Some(Key::Left)).0, "the value changed");
    assert_eq!(sc.settings().value(BRIGHTNESS), 70);
    assert!(draw(&mut sc, &mut p, Some(Key::Enter)).0);
    assert_eq!(sc.settings().value(BRIGHTNESS), 80, "Enter steps the focused row forward");
    draw(&mut sc, &mut p, Some(Key::Down));
    draw(&mut sc, &mut p, Some(Key::Right));
    assert_eq!(sc.settings().value(TIMEOUT), 120, "the focus moved down one row and Right stepped it");
    assert_eq!(draw(&mut sc, &mut p, Some(Key::Back)), (false, true));
}

#[test]
fn a_failed_save_says_why_and_the_next_key_clears_it() {
    let mut sc = SettingsScreen::new(Settings::new(MemStore::new()));
    let mut p = px();
    draw(&mut sc, &mut p, None);
    sc.settings().store().fail = Some(StoreError::Denied);
    draw(&mut sc, &mut p, Some(Key::Right));
    sc.settle();
    assert!(sc.notice().starts_with("Could not save"), "{}", sc.notice());
    sc.settings().store().fail = None;
    draw(&mut sc, &mut p, Some(Key::Down));
    assert_eq!(sc.notice(), "");
}

#[test]
fn a_value_walked_over_many_steps_is_one_write() {
    let mut sc = SettingsScreen::new(Settings::new(MemStore::new()));
    let mut p = px();
    draw(&mut sc, &mut p, None);
    for _ in 0..7 {
        draw(&mut sc, &mut p, Some(Key::Left));
    }
    assert_eq!((sc.settings().value(BRIGHTNESS), sc.settings().store().sets), (10, 0), "shown, not written");
    assert!(sc.pending());
    assert!(sc.settle());
    assert!(!sc.pending());
    assert_eq!(sc.settings().store().sets, 1);
    assert_eq!(get(sc.settings().store(), "display.brightness").as_deref(), Some("10"));
    // there and back again writes nothing
    draw(&mut sc, &mut p, Some(Key::Right));
    draw(&mut sc, &mut p, Some(Key::Left));
    assert!(!sc.pending());
}

#[test]
fn leaving_the_row_or_the_screen_stores_the_stepped_value() {
    let mut sc = SettingsScreen::new(Settings::new(MemStore::new()));
    let mut p = px();
    draw(&mut sc, &mut p, None);
    draw(&mut sc, &mut p, Some(Key::Right));
    draw(&mut sc, &mut p, Some(Key::Down));
    assert_eq!(get(sc.settings().store(), "display.brightness").as_deref(), Some("90"));
    draw(&mut sc, &mut p, Some(Key::Right));
    assert!(draw(&mut sc, &mut p, Some(Key::Back)).1);
    assert_eq!(get(sc.settings().store(), "display.timeout").as_deref(), Some("120"));
}

#[test]
fn a_busy_store_keeps_the_value_waiting_and_holds_the_first_back() {
    let mut sc = SettingsScreen::new(Settings::new(MemStore::new()));
    let mut p = px();
    draw(&mut sc, &mut p, None);
    draw(&mut sc, &mut p, Some(Key::Left));
    sc.settings().store().fail = Some(StoreError::Busy);
    assert!(!sc.settle());
    assert!(sc.pending() && sc.notice().starts_with("Too many"), "{}", sc.notice());
    assert_eq!(sc.settings().value(BRIGHTNESS), 70, "still shown");
    assert!(!draw(&mut sc, &mut p, Some(Key::Back)).1, "the first Back stays");
    sc.settings().store().fail = None;
    assert!(draw(&mut sc, &mut p, Some(Key::Back)).1, "stored on the way out");
    assert_eq!(get(sc.settings().store(), "display.brightness").as_deref(), Some("70"));
    // a store that stays busy lets the second Back through
    draw(&mut sc, &mut p, Some(Key::Left));
    sc.settings().store().fail = Some(StoreError::Busy);
    assert!(!draw(&mut sc, &mut p, Some(Key::Back)).1);
    assert!(draw(&mut sc, &mut p, Some(Key::Back)).1);
}

#[test]
fn a_screen_over_an_unavailable_store_still_draws() {
    let mut m = MemStore::new();
    m.fail = Some(StoreError::Unavailable);
    let mut sc = SettingsScreen::new(Settings::new(m));
    assert!(sc.notice().contains("not available"));
    let mut p = px();
    assert!(draw(&mut sc, &mut p, None).0);
}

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

#[test]
fn the_system_store_maps_the_services_answers() {
    let os = MockOs::new();
    let mut held: Vec<(String, Vec<u8>)> = Vec::new();
    os.serve(id::SYSTEM, move |_, bytes| {
        let (h, req) = msg::decode::<system::Request>(bytes).unwrap();
        match req.unwrap() {
            system::Request::SettingGet { key } => match held.iter().find(|(k, _)| k == key) {
                Some((_, v)) => reply(&h, &system::Reply::Setting { value: v }),
                None => error(&h, lichen_sdk::abi::err::ENOENT),
            },
            system::Request::SettingSet { key, .. } if key.starts_with("radio.") => {
                error(&h, lichen_sdk::abi::err::EROFS)
            }
            system::Request::SettingSet { key: "display.timeout", .. } => error(&h, lichen_sdk::abi::err::EPERM),
            system::Request::SettingSet { key: "input.kbd_backlight", .. } => error(&h, lichen_sdk::abi::err::EAGAIN),
            system::Request::SettingSet { key, value } => {
                held.retain(|(k, _)| k != key);
                held.push((key.to_string(), value.to_vec()));
                reply(&h, &system::Reply::SettingSet)
            }
            _ => error(&h, lichen_sdk::abi::err::ENOSYS),
        }
    });
    let mut s = Settings::new(SystemStore::connect(&os));
    assert!(s.available());
    assert_eq!(s.change(BRIGHTNESS, Dir::Down, false), Ok(70));
    s.reload();
    assert_eq!(s.value(BRIGHTNESS), 70);
    assert_eq!(s.change(TIMEOUT, Dir::Up, false), Err(ChangeError::Store(StoreError::Denied)), "no capability");
    assert_eq!(s.change(KBD, Dir::Up, false), Err(ChangeError::Store(StoreError::Busy)), "the rate limit");
    assert!(s.available(), "a refused change is not a missing store");
    assert_eq!(get(s.store(), "radio.bt"), None);
    assert_eq!(s.store().set("radio.bt", b"1"), Err(StoreError::ReadOnly));
}

#[test]
fn with_no_system_service_the_store_is_unavailable_not_a_hang() {
    let os = MockOs::new();
    let mut s = Settings::new(SystemStore::connect(&os));
    assert!(!s.available());
    assert_eq!(s.change(BRIGHTNESS, Dir::Down, false), Err(ChangeError::Store(StoreError::Unavailable)));
}

#[test]
fn enter_on_the_date_and_time_row_opens_its_page_and_the_arrows_there_change_nothing() {
    let mut sc = SettingsScreen::new(Settings::new(MemStore::new()));
    let mut p = px();
    draw(&mut sc, &mut p, None);
    for _ in 0..DEFS.iter().position(|d| d.key == "time.zone").unwrap() {
        draw(&mut sc, &mut p, Some(Key::Down));
    }
    draw(&mut sc, &mut p, Some(Key::Right));
    assert_eq!(sc.take_page(), None);
    assert_eq!(sc.notice(), "", "an arrow on a page row is no failed change");
    draw(&mut sc, &mut p, Some(Key::Enter));
    assert_eq!(sc.take_page(), Some("time.zone"));
    assert_eq!(sc.take_page(), None, "once");
}

const THEME: usize = 10;

#[test]
fn the_theme_row_is_dark_until_light_is_chosen_and_is_stored_as_text() {
    assert_eq!(DEFS[THEME].key, lichen_ui::SETTING_KEY);
    let mut s = Settings::new(MemStore::new());
    assert_eq!(s.value(THEME), 0, "an empty store is dark");
    assert_eq!(s.change(THEME, Dir::Up, true), Ok(1));
    assert_eq!(get(s.store(), "ui.theme").as_deref(), Some("light"));
    s.reload();
    assert_eq!(s.value(THEME), 1);
    assert_eq!(s.change(THEME, Dir::Up, true), Ok(0), "Enter cycles back");
    assert_eq!(get(s.store(), "ui.theme").as_deref(), Some("dark"));
    // an unknown stored word is the default
    s.store().set("ui.theme", b"sepia").unwrap();
    s.reload();
    assert_eq!(s.value(THEME), 0);
}

#[test]
fn the_pocket_lock_row_is_a_toggle_that_is_off_and_stored_as_a_number() {
    let i = DEFS.iter().position(|d| d.key == "input.pocket_lock").unwrap();
    assert_eq!((DEFS[i].kind, DEFS[i].default), (lichen_settings::model::Kind::Toggle, 0));
    assert!(lichen_abi_public("input.pocket_lock"), "any app may read it, so it must be in PUBLIC_KEYS");
    let mut s = Settings::new(MemStore::new());
    assert_eq!(s.value(i), 0, "off until chosen");
    assert_eq!(s.change(i, Dir::Up, true), Ok(1));
    assert_eq!(get(s.store(), "input.pocket_lock").as_deref(), Some("1"));
    assert_eq!(lichen_settings::screen::value_text(i, 1).as_str(), "On");
}

#[test]
fn the_screensaver_row_is_a_public_toggle_that_is_on_until_switched_off() {
    let i = DEFS.iter().position(|d| d.key == "display.screensaver").unwrap();
    assert_eq!((DEFS[i].kind, DEFS[i].default), (lichen_settings::model::Kind::Toggle, 1));
    assert!(DEFS[i].label.contains("30 s to 5 min"), "the row says when the clock comes");
    assert!(lichen_abi_public("display.screensaver"));
    let mut s = Settings::new(MemStore::new());
    assert_eq!(s.change(i, Dir::Up, true), Ok(0));
    assert_eq!(get(s.store(), "display.screensaver").as_deref(), Some("0"));
}

#[test]
fn the_status_led_row_is_a_public_toggle_that_is_on_until_switched_off() {
    let i = DEFS.iter().position(|d| d.key == "display.status_led").unwrap();
    assert_eq!((DEFS[i].kind, DEFS[i].default), (lichen_settings::model::Kind::Toggle, 1));
    assert!(lichen_abi_public("display.status_led"));
    let mut s = Settings::new(MemStore::new());
    assert_eq!(s.change(i, Dir::Up, true), Ok(0));
    assert_eq!(get(s.store(), "display.status_led").as_deref(), Some("0"));
}

#[test]
fn the_alert_rows_are_public_toggles_that_are_on_until_switched_off() {
    for key in ["ui.alerts", "ui.alert_text", "ui.alert_sound"] {
        let i = DEFS.iter().position(|d| d.key == key).unwrap();
        assert_eq!((DEFS[i].kind, DEFS[i].default), (lichen_settings::model::Kind::Toggle, 1));
        assert!(lichen_abi_public(key));
        let mut s = Settings::new(MemStore::new());
        assert_eq!(s.change(i, Dir::Up, true), Ok(0));
        assert_eq!(get(s.store(), key).as_deref(), Some("0"));
    }
}

fn lichen_abi_public(key: &str) -> bool {
    lichen_sdk::abi::svc::system::PUBLIC_KEYS.contains(&key)
}

#[test]
fn the_pocket_lock_row_is_reachable_with_the_arrows_and_a_right_turns_it_on() {
    let i = DEFS.iter().position(|d| d.key == "input.pocket_lock").unwrap();
    let mut sc = SettingsScreen::new(Settings::new(MemStore::new()));
    let mut p = px();
    draw(&mut sc, &mut p, None);
    for _ in 0..i {
        draw(&mut sc, &mut p, Some(Key::Down));
    }
    draw(&mut sc, &mut p, Some(Key::Right));
    assert_eq!(sc.settings().value(i), 1, "the last row took the key");
    assert_eq!(sc.notice(), "");
}

#[test]
fn the_radio_rows_are_public_switches_that_start_as_a_fresh_badge() {
    let mut s = Settings::new(MemStore::new());
    for (i, key, on) in [(AIRPLANE, "radio.airplane", 0), (WIFI, "radio.wifi", 1), (LORA, "radio.lora", 1)] {
        assert_eq!((DEFS[i].key, s.value(i)), (key, on));
        assert!(lichen_abi_public(key));
        assert_eq!(s.change(i, Dir::Up, true), Ok(1 - on));
        assert_eq!(get(s.store(), key), Some((1 - on).to_string()));
    }
}

#[test]
fn a_damaged_radio_value_shows_as_the_kernel_takes_it() {
    let mut m = MemStore::new();
    for key in ["radio.airplane", "radio.wifi", "radio.lora"] {
        m.set(key, b"yes").unwrap();
    }
    let s = Settings::new(m);
    assert_eq!((s.value(AIRPLANE), s.value(WIFI), s.value(LORA)), (1, 0, 0));
}

#[test]
fn a_radio_switch_is_stored_at_the_key_press_and_airplane_mode_says_it_overrides() {
    let mut sc = SettingsScreen::new(Settings::new(MemStore::new()));
    let mut p = px();
    draw(&mut sc, &mut p, None);
    for _ in 0..AIRPLANE {
        draw(&mut sc, &mut p, Some(Key::Down));
    }
    draw(&mut sc, &mut p, Some(Key::Right));
    assert!(!sc.pending(), "no quiet moment first");
    assert_eq!(get(sc.settings().store(), "radio.airplane").as_deref(), Some("1"));
    use lichen_settings::screen::row_value;
    assert_eq!(row_value(WIFI, 1, true, true).as_str(), "On, off in airplane mode");
    assert_eq!(row_value(LORA, 1, true, true).as_str(), "On, off in airplane mode");
    assert_eq!(row_value(LORA, 0, true, true).as_str(), "Off");
    assert_eq!(row_value(LORA, 1, false, true).as_str(), "On");
    assert_eq!(row_value(AIRPLANE, 1, true, true).as_str(), "On");
}

/// #984: a radio chip that stays on its recovery image has no Wi-Fi and no LoRa, so their rows offer nothing; what the
/// owner chose stays stored, and airplane mode still switches.
#[test]
fn a_radio_chip_on_its_recovery_image_takes_the_switches_away() {
    let mut store = MemStore::new();
    store.set("radio.lora", b"0").unwrap();
    store.no_radio = true;
    let mut sc = SettingsScreen::new(Settings::new(store));
    let mut p = px();
    draw(&mut sc, &mut p, None);
    for _ in 0..WIFI {
        draw(&mut sc, &mut p, Some(Key::Down));
    }
    for key in [Key::Left, Key::Right, Key::Enter] {
        draw(&mut sc, &mut p, Some(key));
        assert_eq!(sc.notice(), lichen_settings::screen::NO_RADIO, "{key:?}");
    }
    let s = sc.settings();
    let works: Vec<_> = (0..DEFS.len()).filter(|&i| !s.works(i)).collect();
    assert_eq!(works, [WIFI, LORA]);
    assert_eq!((s.value(WIFI), s.value(LORA), s.store().sets), (1, 0, 1), "nothing was changed or stored");
    assert_eq!(lichen_settings::screen::row_value(WIFI, 1, false, false).as_str(), "Not available");
    assert_eq!(s.change(AIRPLANE, Dir::Up, false), Ok(1));
    s.store().no_radio = false;
    sc.refocus();
    assert!(sc.settings().works(WIFI), "the chip has its image back");
    assert_eq!(sc.settings().change(WIFI, Dir::Down, false), Ok(0));
}

#[test]
fn the_system_store_knows_the_recovery_image_from_a_fault_and_from_silence() {
    for (state, fw, works) in [
        (system::LinkState::Fault, system::C6_RECOVERY, false),
        (system::LinkState::Fault, "", true),
        (system::LinkState::Up, "", true),
        (system::LinkState::Booting, "", true),
    ] {
        let os = MockOs::new();
        os.serve(id::SYSTEM, move |_, bytes| {
            let (h, req) = msg::decode::<system::Request>(bytes).unwrap();
            match req.unwrap() {
                system::Request::C6Status => reply(&h, &system::Reply::C6(system::C6 { state, fw, resets: 0 })),
                _ => error(&h, lichen_sdk::abi::err::ENOENT),
            }
        });
        assert_eq!(SystemStore::connect(&os).radio(), works, "{state:?} {fw:?}");
    }
    assert!(SystemStore::connect(&MockOs::new()).radio(), "no answer takes nothing away");
}

#[test]
fn the_storage_row_opens_its_page_and_has_no_setting_behind_it() {
    let at = DEFS.iter().position(|d| d.key == "storage").unwrap();
    let mut screen = SettingsScreen::new(Settings::new(MemStore::new()));
    let mut px = vec![0u16; N * N];
    let mut draw = |screen: &mut SettingsScreen<MemStore>, key| {
        render_with(&mut px, N as u16, N as u16, |s| screen.frame(s, key).damage);
    };
    draw(&mut screen, None);
    for _ in 0..at {
        draw(&mut screen, Some(Key::Down));
    }
    for k in [Key::Right, Key::Left] {
        draw(&mut screen, Some(k));
        assert_eq!(screen.take_page(), None);
    }
    draw(&mut screen, Some(Key::Enter));
    assert_eq!(screen.take_page(), Some("storage"));
    assert_eq!(screen.settings().store().sets, 0);
}

/// Left and Right go on while they are held only where the value has two ends (#881): a switch would flip to and fro.
#[test]
fn a_held_arrow_goes_to_the_end_of_a_range_and_moves_nothing_else() {
    let mut s = SettingsScreen::new(Settings::new(MemStore::new()));
    let mut buf = vec![0u16; N * N];
    let mut frame =
        |s: &mut SettingsScreen<MemStore>, key| render_with(&mut buf, N as u16, N as u16, |f| s.frame(f, key).damage);
    frame(&mut s, None);
    for (i, def) in DEFS.iter().enumerate() {
        if s.slides() {
            for key in [Key::Right, Key::Left] {
                for _ in 0..40 {
                    frame(&mut s, Some(key));
                }
                let end = s.settings().value(i);
                frame(&mut s, Some(key));
                assert_eq!(s.settings().value(i), end, "{}", def.key);
            }
        }
        assert_eq!(s.slides(), [BRIGHTNESS, TIMEOUT, VOLUME, AIR].contains(&i), "{}", def.key);
        frame(&mut s, Some(Key::Down));
    }
}

/// The row whose value the sensor service keeps (#771).
const AIR: usize = DEFS.len() - 1;

#[test]
fn the_air_temperature_is_corrected_in_half_degrees_and_enter_takes_it_back() {
    let k = DEFS[AIR].kind;
    assert_eq!((k, value_text(AIR, DEFS[AIR].default).as_str().to_string()), (Kind::Offset, "As measured".to_string()));
    let mut s = Settings::new(MemStore::new());
    for (dir, text, stored) in [
        (Dir::Down, "0.5 C less", "-500"),
        (Dir::Down, "1.0 C less", "-1000"),
        (Dir::Up, "0.5 C less", "-500"),
        (Dir::Up, "As measured", "0"),
        (Dir::Up, "0.5 C more", "500"),
    ] {
        let v = s.change(AIR, dir, false).unwrap();
        assert_eq!(value_text(AIR, v).as_str(), text);
        assert_eq!(get(s.store(), "sensor.offset").as_deref(), Some(stored));
        s.reload();
        assert_eq!(s.value(AIR), v);
    }
    let down = (0..60).fold(DEFS[AIR].default, |v, _| step(k, v, Dir::Down, false));
    let up = (0..60).fold(DEFS[AIR].default, |v, _| step(k, v, Dir::Up, false));
    assert_eq!((offset_mc(down), offset_mc(up)), (-10_000, 10_000));
    assert_eq!((value_text(AIR, down).as_str(), value_text(AIR, up).as_str()), ("10.0 C less", "10.0 C more"));
    assert_eq!(offset_mc(step(k, down, Dir::Up, true)), 0);
}

#[test]
fn the_correction_is_the_sensor_services_and_its_failure_is_that_rows_alone() {
    let os = MockOs::new();
    os.serve(id::SYSTEM, |_, bytes| {
        error(&msg::decode::<system::Request>(bytes).unwrap().0, lichen_sdk::abi::err::ENOENT)
    });
    let mut held = -2_250;
    os.serve(id::SENSOR, move |_, bytes| {
        let (h, req) = msg::decode::<sensor::Request>(bytes).unwrap();
        let off = sensor::SensorInfo { state: sensor::State::Disabled, min_interval_ms: 0, error: 0 };
        match req.unwrap() {
            sensor::Request::Info => {
                reply(&h, &sensor::Reply::Info { env: off, motion: off, armed: false, offset_mc: held })
            }
            sensor::Request::Calibrate { offset_mc: 10_000 } => error(&h, lichen_sdk::abi::err::EIO),
            sensor::Request::Calibrate { offset_mc } => {
                held = offset_mc;
                reply(&h, &sensor::Reply::Calibrated)
            }
            _ => error(&h, lichen_sdk::abi::err::ENOSYS),
        }
    });
    let mut s = Settings::new(SystemStore::connect(&os));
    assert_eq!(offset_mc(s.value(AIR)), -2_000, "between two steps: the one nearer to none");
    assert_eq!(s.change(AIR, Dir::Down, false).map(offset_mc), Ok(-2_500));
    assert_eq!(get(s.store(), "sensor.offset").as_deref(), Some("-2500"));
    assert!(s.store().set("sensor.offset", b"10000").is_err() && s.available());

    // no sensor service: the row says as measured, a change does not stick, the other rows go on
    let os = MockOs::new();
    os.serve(id::SYSTEM, |_, bytes| {
        error(&msg::decode::<system::Request>(bytes).unwrap().0, lichen_sdk::abi::err::ENOENT)
    });
    let mut s = Settings::new(SystemStore::connect(&os));
    assert_eq!((offset_mc(s.value(AIR)), s.available()), (0, true));
    assert_eq!(s.change(AIR, Dir::Down, false), Err(ChangeError::Store(StoreError::NotSet)));
    assert_eq!((offset_mc(s.value(AIR)), s.available()), (0, true));
}
