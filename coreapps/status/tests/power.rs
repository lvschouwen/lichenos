//! The Power screen (#859) over a scripted port and over the SDK's mock system service: the second Enter confirms, the
//! question times out and Back clears it before it leaves, a refusal is shown with its reason, the final state says what
//! to expect.
use lichen_home::present::render_with;
use lichen_sdk::abi::msg::{self, Payload};
use lichen_sdk::abi::svc::id;
use lichen_sdk::abi::svc::system::{PowerOp, Reply, Request};
use lichen_sdk::mock::{Answer, MockOs};
use lichen_sdk::Error;
use lichen_status::power::{notice, Op, PowerPort, PowerScreen, View, CONFIRM_MS};
use lichen_status::SystemPower;
use lichen_ui::Key;
use std::cell::RefCell;
use std::rc::Rc;

const N: u16 = 720;

#[derive(Clone, Default)]
struct Fake(Rc<RefCell<(Vec<&'static str>, Option<Error>)>>);

impl PowerPort for Fake {
    fn restart(&mut self) -> Result<(), Error> {
        let mut f = self.0.borrow_mut();
        f.0.push("restart");
        f.1.map_or(Ok(()), Err)
    }
    fn power_off(&mut self) -> Result<(), Error> {
        let mut f = self.0.borrow_mut();
        f.0.push("off");
        f.1.map_or(Ok(()), Err)
    }
}

fn press(p: &mut PowerScreen<Fake>, px: &mut [u16], k: Option<Key>, now: u32) -> bool {
    let mut exit = false;
    render_with(px, N, N, |s| {
        let f = p.frame(s, k, now);
        exit = f.exit;
        f.damage
    });
    exit
}

fn buf() -> Vec<u16> {
    vec![0u16; N as usize * N as usize]
}

#[test]
fn the_first_enter_asks_the_second_does_it() {
    let f = Fake::default();
    let mut p = PowerScreen::new(f.clone());
    let mut px = buf();
    press(&mut p, &mut px, None, 0);
    press(&mut p, &mut px, Some(Key::Enter), 100);
    assert_eq!(p.asking(), Some(Op::Restart));
    assert!(f.0.borrow().0.is_empty(), "nothing is sent by the first Enter (R3)");
    press(&mut p, &mut px, Some(Key::Enter), 200);
    assert_eq!(f.0.borrow().0, ["restart"]);
    assert_eq!(p.going(), Some(Op::Restart));
    // once it is taken no further key does anything
    press(&mut p, &mut px, Some(Key::Enter), 300);
    assert_eq!(f.0.borrow().0, ["restart"]);
}

#[test]
fn power_off_is_the_second_button_and_says_what_to_expect() {
    let f = Fake::default();
    let mut p = PowerScreen::new(f.clone());
    let mut px = buf();
    press(&mut p, &mut px, None, 0);
    press(&mut p, &mut px, Some(Key::Down), 10);
    press(&mut p, &mut px, Some(Key::Enter), 20);
    assert_eq!(p.asking(), Some(Op::PowerOff));
    press(&mut p, &mut px, Some(Key::Enter), 30);
    assert_eq!(f.0.borrow().0, ["off"]);
    let n = notice(View::Going(Op::PowerOff));
    let all = format!("{} {} {}", n[0].as_str(), n[1].as_str(), n[2].as_str());
    assert!(all.contains("30 s") && all.contains("USB") && all.contains("power button"), "{all}");
    assert!(notice(View::Going(Op::Restart))[0].as_str().contains("Restarting"));
}

#[test]
fn the_question_times_out_and_other_keys_cancel_it() {
    let f = Fake::default();
    let mut p = PowerScreen::new(f.clone());
    let mut px = buf();
    press(&mut p, &mut px, None, 0);
    press(&mut p, &mut px, Some(Key::Enter), 1000);
    p.tick(1000 + CONFIRM_MS - 1);
    assert_eq!(p.asking(), Some(Op::Restart));
    p.tick(1000 + CONFIRM_MS);
    assert_eq!(p.asking(), None, "it ends by itself");
    press(&mut p, &mut px, Some(Key::Enter), 9000);
    assert!(p.asking().is_some());
    press(&mut p, &mut px, Some(Key::Down), 9100);
    assert_eq!(p.asking(), None, "moving away cancels it");
    assert!(f.0.borrow().0.is_empty());
}

#[test]
fn back_clears_the_question_before_it_leaves() {
    let f = Fake::default();
    let mut p = PowerScreen::new(f.clone());
    let mut px = buf();
    press(&mut p, &mut px, None, 0);
    press(&mut p, &mut px, Some(Key::Enter), 10);
    assert!(!press(&mut p, &mut px, Some(Key::Back), 20), "the first Back only cancels (R6)");
    assert_eq!(p.asking(), None);
    assert!(press(&mut p, &mut px, Some(Key::Back), 30), "the second leaves");
    assert!(f.0.borrow().0.is_empty());
}

#[test]
fn a_refusal_is_shown_with_its_reason_and_nothing_is_going() {
    let f = Fake::default();
    f.0.borrow_mut().1 = Some(Error::BUSY);
    let mut p = PowerScreen::new(f.clone());
    let mut px = buf();
    press(&mut p, &mut px, None, 0);
    press(&mut p, &mut px, Some(Key::Enter), 10);
    press(&mut p, &mut px, Some(Key::Enter), 20);
    assert_eq!(p.going(), None);
    assert!(notice(View::Failed(Error::BUSY))[0].as_str().contains("already under way"));
    assert!(notice(View::Failed(Error::PERM))[0].as_str().contains("not allowed"));
    assert!(notice(View::Failed(Error::NODEV))[0].as_str().contains("not available"));
}

fn reply<'a, P: Payload<'a>>(h: &msg::Header, p: &P) -> Answer {
    let mut out = [0u8; msg::MSG_MAX];
    let n = msg::encode_at(p, h.version, h.txn, &mut out).unwrap();
    out[..n].to_vec().into()
}

/// The real port sends the system service's POWER op: Reboot for Restart, PowerOff for Power off.
#[test]
fn the_system_port_sends_the_power_op() {
    let os = MockOs::new();
    let seen: Rc<RefCell<Vec<PowerOp>>> = Rc::default();
    let s2 = seen.clone();
    os.serve(id::SYSTEM, move |_, bytes| {
        let (h, req) = msg::decode::<Request>(bytes).unwrap();
        match req.unwrap() {
            Request::Power { op } => {
                s2.borrow_mut().push(op);
                reply(&h, &Reply::PowerAccepted)
            }
            _ => panic!("only POWER"),
        }
    });
    let mut port = SystemPower::connect(&os);
    port.restart().unwrap();
    port.power_off().unwrap();
    assert_eq!(*seen.borrow(), [PowerOp::Reboot, PowerOp::PowerOff]);
    let none = MockOs::new();
    assert_eq!(SystemPower::connect(&none).restart(), Err(Error::NODEV));
}

/// Enter on the last row of the Status list opens the Power screen, once (the app then shows it).
#[test]
fn the_status_list_opens_the_power_screen_from_its_row() {
    use lichen_status::rows::POWER_ROW;
    use lichen_status::{SdkPlatform, Status};
    let os = MockOs::new();
    let mut status = Status::new(SdkPlatform::connect(&os));
    let mut px = buf();
    let mut frame = |k: Option<Key>, st: &mut Status<_>| {
        render_with(&mut px, N, N, |s| st.frame(s, k).damage);
    };
    frame(None, &mut status);
    for _ in 0..POWER_ROW {
        frame(Some(Key::Down), &mut status);
    }
    assert_eq!(status.take_page(), None, "nothing opens before Enter");
    frame(Some(Key::Enter), &mut status);
    assert_eq!(status.take_page(), Some(lichen_status::Page::Power));
    assert_eq!(status.take_page(), None, "once");
}
