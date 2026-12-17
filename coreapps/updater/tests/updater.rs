//! The Updater over a scripted platform, and over the SDK's mock system service: every state of the status in words, the
//! action button, the cancel that asks twice, and the refusals with their reasons.
use lichen_home::present::render_with;
use lichen_sdk::abi::msg::{self, Payload};
use lichen_sdk::abi::svc::id;
use lichen_sdk::abi::svc::system::{Reply, Request};
use lichen_sdk::abi::svc::updater::Status;
use lichen_sdk::mock::{Answer, MockOs};
use lichen_sdk::system::Label;
use lichen_sdk::updater::{Phase, SlotState, UpdaterStatus, NO_SLOT};
use lichen_sdk::Error;
use lichen_ui::Key;
use lichen_updater::screen::{action_for, Action};
use lichen_updater::{text, Platform, SdkPlatform, Updater};
use std::cell::RefCell;
use std::rc::Rc;

const N: u16 = 720;

fn st(phase: Phase) -> UpdaterStatus {
    UpdaterStatus {
        phase,
        slot: 0,
        version: 5,
        running: SlotState::Good,
        other: SlotState::Empty,
        preferred: 0,
        c6_fw: 0,
        progress: 0,
        reason: Label::new(""),
    }
}

#[derive(Default)]
struct Log {
    status: Option<UpdaterStatus>,
    calls: Vec<&'static str>,
    refuse: Option<Error>,
}

#[derive(Clone)]
struct Fake(Rc<RefCell<Log>>);

impl Platform for Fake {
    fn status(&mut self) -> Option<UpdaterStatus> {
        self.0.borrow().status
    }
    fn install(&mut self) -> Result<(), Error> {
        let mut l = self.0.borrow_mut();
        l.calls.push("install");
        l.refuse.map_or(Ok(()), Err)
    }
    fn abort(&mut self) -> Result<(), Error> {
        self.0.borrow_mut().calls.push("abort");
        Ok(())
    }
    fn restart(&mut self) -> Result<(), Error> {
        self.0.borrow_mut().calls.push("restart");
        Ok(())
    }
}

fn press(u: &mut Updater<Fake>, px: &mut [u16], k: Option<Key>) {
    render_with(px, N, N, |s| u.frame(s, k).damage);
}

/// Down to the action button (six rows above it), then Enter.
fn enter_action(u: &mut Updater<Fake>, px: &mut [u16]) {
    press(u, px, None);
    for _ in 0..6 {
        press(u, px, Some(Key::Down));
    }
    press(u, px, Some(Key::Enter));
}

#[test]
fn every_row_reads_in_words_and_an_absent_service_reads_unavailable() {
    let s = UpdaterStatus { other: SlotState::Trial, preferred: 1, ..st(Phase::Staged) };
    let s = UpdaterStatus { c6_fw: 0xAB, ..s };
    assert_eq!(text::running(&s).as_str(), "Slot a, version 5");
    assert_eq!(text::state_name(s.running), "Confirmed");
    assert_eq!(text::state_name(s.other), "On trial");
    assert_eq!(text::next_start(&s).as_str(), "Slot b (new, on trial)");
    assert_eq!(text::c6_pair(&s).as_str(), "Installed for slot b");
    assert_eq!(text::update(&s).as_str(), "Ready: restart to try it");
    let w = UpdaterStatus { progress: 427, ..st(Phase::Writing) };
    assert_eq!(text::update(&w).as_str(), "Writing 42%");
    assert_eq!(text::running(&UpdaterStatus { slot: NO_SLOT, ..st(Phase::Idle) }).as_str(), "version 5");

    let log = Rc::new(RefCell::new(Log::default()));
    let mut u = Updater::new(Fake(log));
    let mut px = vec![0u16; (N as usize) * (N as usize)];
    press(&mut u, &mut px, None);
    assert!(u.status().is_none());
    // no action to offer, and the screen says so (R11)
    let notice = text::notice(&st(Phase::Idle));
    assert!(notice[0].as_str().contains("/update/") || notice[1].as_str().contains("/update/"));
}

#[test]
fn the_kernels_refusals_are_shown_with_their_reason_and_what_to_do() {
    for (reason, word) in [
        ("sig_unknown_key", "no key"),
        ("sig_bad", "signature is wrong"),
        ("sig_rollback", "older than the system running"),
        ("not_confirmed", "not been confirmed"),
        ("manifest_read", "/update/manifest.sig"),
        ("sd_read", "card could not be read"),
        ("bundle_layout", "c6.bundle"),
        ("p4_no_manifest", "p4.bin"),
        ("not_good", "not been confirmed"),
    ] {
        let l = text::reason(reason);
        let all = format!("{} {}", l[0].as_str(), l[1].as_str());
        assert!(all.to_lowercase().contains(&word.to_lowercase()) || reason == "sig_unknown_key", "{reason}: {all}");
        assert!(!l[1].as_str().is_empty(), "{reason}: what to do next");
    }
    assert!(text::reason("sig_unknown_key")[0].as_str().contains("no key"));
    // a reason the table lacks is shown, never dropped
    assert!(text::reason("c6_odd_thing")[1].as_str().contains("c6_odd_thing"));
    let failed = UpdaterStatus { reason: Label::new("sig_rollback"), ..st(Phase::Failed) };
    assert!(text::notice(&failed)[0].as_str().contains("older"));
    // Restart, never Reboot (R9)
    assert!(Action::Restart.label(false).contains("Restart"));
}

#[test]
fn enter_installs_and_a_refusal_ends_with_the_next_key() {
    let log = Rc::new(RefCell::new(Log { status: Some(st(Phase::Idle)), ..Log::default() }));
    log.borrow_mut().refuse = Some(Error::BUSY);
    let mut u = Updater::new(Fake(log.clone()));
    let mut px = vec![0u16; (N as usize) * (N as usize)];
    enter_action(&mut u, &mut px);
    assert_eq!(log.borrow().calls, ["install"]);
    // the refusal is on screen until a key moves on
    press(&mut u, &mut px, Some(Key::Up));
    log.borrow_mut().refuse = None;
    press(&mut u, &mut px, Some(Key::Down));
    press(&mut u, &mut px, Some(Key::Enter));
    assert_eq!(log.borrow().calls, ["install", "install"]);
    assert_eq!(action_for(&st(Phase::Failed)), Action::Install, "a failed update can be tried again");
}

#[test]
fn cancel_asks_twice_and_restart_waits_for_the_owner() {
    let log = Rc::new(RefCell::new(Log { status: Some(st(Phase::Writing)), ..Log::default() }));
    let mut u = Updater::new(Fake(log.clone()));
    assert!(u.busy());
    let mut px = vec![0u16; (N as usize) * (N as usize)];
    enter_action(&mut u, &mut px);
    assert!(log.borrow().calls.is_empty(), "the first Enter only asks (R3)");
    press(&mut u, &mut px, Some(Key::Enter));
    assert_eq!(log.borrow().calls, ["abort"]);
    // Back never cancels a running update
    let mut back = false;
    render_with(&mut px, N, N, |s| {
        let o = u.frame(s, Some(Key::Back));
        back = o.back;
        o.damage
    });
    assert!(back);
    assert_eq!(log.borrow().calls, ["abort"]);

    log.borrow_mut().status = Some(UpdaterStatus { other: SlotState::Trial, preferred: 1, ..st(Phase::Staged) });
    u.refresh();
    assert!(!u.busy());
    press(&mut u, &mut px, Some(Key::Enter));
    assert_eq!(log.borrow().calls, ["abort", "restart"]);
}

fn reply<'a, P: Payload<'a>>(h: &msg::Header, p: &P) -> Answer {
    let mut out = [0u8; msg::MSG_MAX];
    let n = msg::encode_at(p, h.version, h.txn, &mut out).unwrap();
    out[..n].to_vec().into()
}

/// The real platform over a scripted system service: an install that the kernel then refuses for its signature.
#[test]
fn the_sdk_platform_reaches_the_service_and_shows_its_refusal() {
    let os = MockOs::new();
    let phase = Rc::new(RefCell::new((Phase::Idle, "")));
    let p2 = phase.clone();
    let paths: Rc<RefCell<Vec<String>>> = Rc::default();
    let q = paths.clone();
    os.serve(id::SYSTEM, move |_, bytes| {
        let (h, req) = msg::decode::<Request>(bytes).unwrap();
        match req.unwrap() {
            Request::UpdaterStatus => {
                let (phase, reason) = *p2.borrow();
                reply(
                    &h,
                    &Reply::UpdaterStatus(Status {
                        phase,
                        slot: 1,
                        version: 7,
                        running: SlotState::Good,
                        other: SlotState::Empty,
                        preferred: 1,
                        c6_fw: 0,
                        progress: 0,
                        reason,
                    }),
                )
            }
            Request::UpdaterInstall(i) => {
                *q.borrow_mut() = vec![i.manifest.into(), i.image.into(), i.c6.into()];
                // the kernel read the manifest and refused it
                *p2.borrow_mut() = (Phase::Failed, "sig_rollback");
                reply(&h, &Reply::UpdaterAccepted)
            }
            _ => {
                let mut out = [0u8; msg::MSG_MAX];
                let hh = msg::Header { kind: msg::Kind::Request, ..h };
                let n = msg::encode_error(&hh, lichen_sdk::abi::err::ENOSYS, &mut out).unwrap();
                out[..n].to_vec().into()
            }
        }
    });
    let mut p = SdkPlatform::connect(&os);
    let s = p.status().unwrap();
    assert_eq!((s.phase, s.slot, s.version), (Phase::Idle, 1, 7));
    p.install().unwrap();
    assert_eq!(*paths.borrow(), ["/update/manifest.sig", "/update/p4.bin", "/update/c6.bundle"]);
    let s = p.status().unwrap();
    assert_eq!((s.phase, s.reason.as_str()), (Phase::Failed, "sig_rollback"));
    assert!(text::notice(&s)[0].as_str().contains("older"));
    // a service that is not there reads unavailable and refuses cleanly
    let none = MockOs::new();
    let mut p = SdkPlatform::connect(&none);
    assert!(p.status().is_none());
    assert_eq!(p.install(), Err(Error::NODEV));
}

/// The Installed apps button is below the update button, there in every state, and opens the page once.
#[test]
fn the_apps_button_opens_the_apps_page_once() {
    let log = Rc::new(RefCell::new(Log { status: Some(st(Phase::Idle)), ..Log::default() }));
    let mut u = Updater::new(Fake(log.clone()));
    let mut px = vec![0u16; (N as usize) * (N as usize)];
    enter_action(&mut u, &mut px);
    log.borrow_mut().calls.clear();
    assert!(!u.take_apps());
    press(&mut u, &mut px, Some(Key::Down));
    press(&mut u, &mut px, Some(Key::Enter));
    assert!(u.take_apps(), "below the update button");
    assert!(!u.take_apps());
    assert!(log.borrow().calls.is_empty(), "the update flow was not touched");
}
