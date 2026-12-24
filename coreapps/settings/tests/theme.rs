//! The Settings screen follows its theme row (#926). Its own test binary: the palette mode is process-wide, and the
//! screens of the other settings tests would reset it mid-frame.
use lichen_home::present::render_with;
use lichen_sdk::abi::msg;
use lichen_sdk::abi::svc::{id, system};
use lichen_sdk::mock::{Answer, MockOs};
use lichen_settings::{MemStore, Settings, SettingsScreen, Store, DEFS};
use lichen_ui::{mode, Key, Mode};

/// The tests of this binary take turns: they set the process-wide mode.
static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());

const N: usize = 720;

fn answer(os: &MockOs, stored: Option<&'static [u8]>) {
    os.serve(id::SYSTEM, move |_, bytes| {
        let (h, _) = msg::decode::<system::Request>(bytes).unwrap();
        let mut out = [0u8; msg::MSG_MAX];
        let n = match stored {
            Some(v) => msg::encode_at(&system::Reply::Setting { value: v }, h.version, h.txn, &mut out).unwrap(),
            None => {
                let h = msg::Header { kind: msg::Kind::Request, ..h };
                msg::encode_error(&h, lichen_sdk::abi::err::ENOENT, &mut out).unwrap()
            }
        };
        Answer::from(out[..n].to_vec())
    });
}

#[test]
fn an_app_reads_the_stored_theme_at_startup_and_keeps_dark_otherwise() {
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let os = MockOs::new();
    lichen_home::present::load_theme(&os);
    assert_eq!(mode(), Mode::Dark, "no system service");
    answer(&os, Some(b"light"));
    lichen_home::present::load_theme(&os);
    assert_eq!(mode(), Mode::Light);
    answer(&os, None);
    lichen_home::present::load_theme(&os);
    assert_eq!(mode(), Mode::Dark, "not set");
    answer(&os, Some(b"sepia"));
    lichen_home::present::load_theme(&os);
    assert_eq!(mode(), Mode::Dark, "unknown word");
}

#[test]
fn choosing_light_in_the_screen_repaints_it_in_the_light_palette() {
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    lichen_ui::set_mode(Mode::Dark);
    let mut store = MemStore::new();
    store.set("ui.theme", b"dark").unwrap();
    let mut screen = SettingsScreen::new(Settings::new(store));
    let mut px = vec![0u16; N * N];
    let mut draw = |screen: &mut SettingsScreen<MemStore>, key| {
        render_with(&mut px, N as u16, N as u16, |s| screen.frame(s, key).damage);
        px[0]
    };
    let raw = |r: u8, g: u8, b: u8| (u16::from(r) << 11) | (u16::from(g) << 5) | u16::from(b);
    assert_eq!(draw(&mut screen, None), raw(2, 6, 4), "dark sheet");
    for _ in 0..DEFS.iter().position(|d| d.key == lichen_ui::SETTING_KEY).unwrap() {
        draw(&mut screen, Some(Key::Down));
    }
    draw(&mut screen, Some(Key::Enter));
    assert_eq!(px[0], raw(31, 60, 26), "the cream sheet once light is chosen");
    lichen_ui::set_mode(lichen_ui::Mode::Dark);
}
