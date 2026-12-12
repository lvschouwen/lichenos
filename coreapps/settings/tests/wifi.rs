//! The Wi-Fi page over the real wire: `SystemPort` against the SDK's mock kernel, which answers the system service's Wi-Fi
//! ops as the kernel does (scan list, join, leave), with no secret service and no net service (as the badge has today).
use lichen_home::present::render_with;
use lichen_sdk::abi::msg::{self, Payload};
use lichen_sdk::abi::svc::id;
use lichen_sdk::abi::svc::system::{self as sys, Reply, Request, ScanState, WifiAuth, WifiFail, WifiSta};
use lichen_sdk::mock::{Answer, MockOs};
use lichen_settings::port::SystemPort;
use lichen_settings::wifiscreen::{Press, WifiScreen};
use lichen_ui::Key;
use std::cell::RefCell;
use std::rc::Rc;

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

#[derive(Default)]
struct Radio {
    scanned: bool,
    joined: Option<(Vec<u8>, Vec<u8>)>,
    /// The sealed list the kernel keeps: it saves a typed network the first time the station is up.
    saved: Vec<Vec<u8>>,
}

fn kernel(os: &MockOs) -> Rc<RefCell<Radio>> {
    let radio: Rc<RefCell<Radio>> = Rc::default();
    let r = radio.clone();
    os.serve(id::SYSTEM, move |_, bytes| {
        let (h, req) = msg::decode::<Request>(bytes).unwrap();
        let mut r = r.borrow_mut();
        match req.unwrap() {
            Request::WifiScan => {
                r.scanned = true;
                reply(&h, &Reply::WifiScanAsked)
            }
            Request::WifiStatus => {
                if let Some((n, _)) = r.joined.clone() {
                    if !r.saved.contains(&n) {
                        r.saved.push(n);
                    }
                }
                reply(
                    &h,
                    &Reply::Wifi(sys::WifiStatus {
                        sta: if r.joined.is_some() { WifiSta::Up } else { WifiSta::Off },
                        fail: WifiFail::None,
                        halted: false,
                        wanted: r.joined.is_some(),
                        rssi: -52,
                        channel: 6,
                        scan: if r.scanned { ScanState::Done } else { ScanState::Idle },
                        scan_count: 2,
                    }),
                )
            }
            Request::WifiAp { index: 0 } => {
                reply(&h, &Reply::WifiAp(sys::WifiAp { ssid: b"lab", rssi: -50, channel: 6, auth: WifiAuth::Wpa2 }))
            }
            Request::WifiAp { index: 1 } => {
                reply(&h, &Reply::WifiAp(sys::WifiAp { ssid: b"guest", rssi: -75, channel: 1, auth: WifiAuth::Open }))
            }
            Request::WifiAp { .. } => error(&h, lichen_sdk::abi::err::ENOENT),
            Request::WifiJoin { ssid, psk } => {
                r.joined = Some((ssid.to_vec(), psk.0.to_vec()));
                reply(&h, &Reply::WifiJoined)
            }
            Request::WifiLeave => {
                r.joined = None;
                reply(&h, &Reply::WifiLeft)
            }
            Request::WifiSaved { index } => match r.saved.get(usize::from(index)) {
                Some(n) => reply(&h, &Reply::WifiSaved { ssid: n, active: true }),
                None => error(&h, lichen_sdk::abi::err::ENOENT),
            },
            Request::WifiForget { ssid } => {
                r.saved.retain(|n| n != ssid);
                r.joined = None;
                reply(&h, &Reply::WifiForgotten)
            }
            Request::WifiJoinSaved { ssid } => {
                r.joined = Some((ssid.to_vec(), Vec::new()));
                reply(&h, &Reply::WifiJoinedSaved)
            }
            _ => error(&h, lichen_sdk::abi::err::ENOSYS),
        }
    });
    radio
}

fn draw(sc: &mut WifiScreen<SystemPort<&MockOs>>, px: &mut [u16], p: Option<Press>, now: u32) -> (bool, bool) {
    let mut exit = false;
    let d = render_with(px, N as u16, N as u16, |s| {
        let f = sc.frame(s, p, now);
        exit = f.exit;
        f.damage
    });
    (d.is_some(), exit)
}

#[test]
fn scan_choose_type_join_and_leave_over_the_wire() {
    let os = MockOs::new();
    let radio = kernel(&os);
    let mut sc = WifiScreen::new(SystemPort::connect(&os), 0);
    assert!(radio.borrow().scanned, "opening asks for a scan");
    let mut px = vec![0xDEADu16; N * N];
    assert!(draw(&mut sc, &mut px, None, 0).0, "the first frame paints");
    sc.poll(600);
    // Down to the first network (row 0 is Scan), Enter opens the password page
    draw(&mut sc, &mut px, Some(Press::Key(Key::Down)), 700);
    draw(&mut sc, &mut px, Some(Press::Key(Key::Enter)), 800);
    for c in "correct horse".chars() {
        assert!(draw(&mut sc, &mut px, Some(Press::Char(c)), 900).0, "every key shows something");
    }
    draw(&mut sc, &mut px, Some(Press::Key(Key::Enter)), 1000);
    assert_eq!(radio.borrow().joined, Some((b"lab".to_vec(), b"correct horse".to_vec())));
    sc.poll(1600);
    assert_eq!(sc.wifi().rows(), 4, "Scan, Disconnect, the saved network and the other scanned one");
    // the saved network is forgotten with Delete, twice; the kernel drops the join with it
    draw(&mut sc, &mut px, Some(Press::Key(Key::Down)), 1700);
    draw(&mut sc, &mut px, Some(Press::Key(Key::Down)), 1800);
    draw(&mut sc, &mut px, Some(Press::Backspace), 1900);
    assert!(radio.borrow().joined.is_some(), "the first Delete only asks");
    draw(&mut sc, &mut px, Some(Press::Backspace), 2000);
    assert!(radio.borrow().joined.is_none() && radio.borrow().saved.is_empty());
    assert!(draw(&mut sc, &mut px, Some(Press::Key(Key::Back)), 2100).1, "Back leaves the page");
}

#[test]
fn with_no_system_service_the_page_says_so_and_still_draws() {
    let os = MockOs::new();
    let mut sc = WifiScreen::new(SystemPort::connect(&os), 0);
    let mut px = vec![0xDEADu16; N * N];
    assert!(draw(&mut sc, &mut px, None, 0).0);
    assert!(sc.wifi().status().is_none());
    assert_eq!(sc.wifi().rows(), 1);
}

#[test]
fn the_focus_goes_to_the_first_row_when_the_action_rows_change() {
    // an open network joins at once: Disconnect and Forget appear above the networks, and the Enter that follows a Down
    // must not land on a row that moved under the focus
    let os = MockOs::new();
    let radio = kernel(&os);
    let mut sc = WifiScreen::new(SystemPort::connect(&os), 0);
    let mut px = vec![0xDEADu16; N * N];
    draw(&mut sc, &mut px, None, 0);
    sc.poll(600);
    for _ in 0..4 {
        draw(&mut sc, &mut px, Some(Press::Key(Key::Down)), 700); // Scan, lab, guest... wraps over the 3 rows
    }
    // rows are Scan, lab, guest: 4 downs from Scan land on lab; walk to guest and join it
    draw(&mut sc, &mut px, Some(Press::Key(Key::Down)), 800);
    draw(&mut sc, &mut px, Some(Press::Key(Key::Enter)), 900);
    assert_eq!(radio.borrow().joined.as_ref().map(|j| j.0.clone()), Some(b"guest".to_vec()));
    // the burst continues: Enter on the new first row is Scan, not Disconnect or Forget
    draw(&mut sc, &mut px, Some(Press::Key(Key::Enter)), 1000);
    assert!(radio.borrow().joined.is_some(), "the next Enter was not Disconnect or Forget");
}
