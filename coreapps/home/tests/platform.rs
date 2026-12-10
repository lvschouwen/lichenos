//! `SdkPlatform` over the SDK's mock kernel: the card, the SD app directory, battery and the spawn request.
use lichen_home::apps::AppList;
use lichen_home::platform::{battery_percent, Child, LaunchError, Sd, SdkPlatform, CORE_APPS};
use lichen_home::Platform;
use lichen_sdk::abi::msg::{self, Payload};
use lichen_sdk::abi::svc::fs::{self, Card, DirEntry, FileKind};
use lichen_sdk::abi::svc::system::{self, Health};
use lichen_sdk::abi::svc::{id, proc};
use lichen_sdk::mock::{Answer, MockOs};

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

fn serve_fs(os: &MockOs, card: Card, dirs: &'static [&'static str]) {
    let mut pos = 0;
    os.serve(id::FS, move |_, bytes| {
        let (h, req) = msg::decode::<fs::Request>(bytes).unwrap();
        match req.unwrap() {
            fs::Request::Card => reply(&h, &fs::Reply::Card(card)),
            fs::Request::Open { .. } => reply(&h, &fs::Reply::Opened { file: 1 }),
            fs::Request::ReadDir { .. } => {
                let e = dirs.get(pos).map(|n| DirEntry { name: n, kind: FileKind::Dir, size: 0, truncated: false });
                pos += 1;
                reply(&h, &fs::Reply::Entry(e))
            }
            fs::Request::Close { .. } => reply(&h, &fs::Reply::Closed),
            _ => error(&h, lichen_sdk::abi::err::ENOSYS),
        }
    });
}

fn serve_system(os: &MockOs, mv: u16) {
    os.serve(id::SYSTEM, move |_, bytes| {
        let (h, _) = msg::decode::<system::Request>(bytes).unwrap();
        let hl = Health {
            internal_free: 0,
            psram_free: 0,
            procs: 1,
            faults: 0,
            temp_mc: 0,
            battery_mv: mv,
            storage_degraded: false,
        };
        reply(&h, &system::Reply::Health(hl))
    });
}

fn serve_proc(os: &MockOs, result: Result<u32, isize>) {
    os.serve(id::PROC, move |_, bytes| {
        let (h, req) = msg::decode::<proc::Request>(bytes).unwrap();
        match (req.unwrap(), result) {
            (proc::Request::Spawn { name, .. }, Ok(pid)) => {
                assert_eq!(name, "Settings");
                reply(&h, &proc::Reply::Spawned { pid })
            }
            (proc::Request::Kill { pid }, Ok(want)) if pid == want => reply(&h, &proc::Reply::KillSent),
            (proc::Request::Wait { pid }, Ok(want)) if pid == want => {
                reply(&h, &proc::Reply::Killed { reason: proc::EndReason::Killed })
            }
            (_, Err(code)) => error(&h, code),
            _ => error(&h, lichen_sdk::abi::err::ENOSYS),
        }
    });
}

const READY: Card = Card { present: true, mounted: true, read_only: false, capacity: 1 << 30 };

#[test]
fn core_apps_plus_sd_apps_and_a_core_name_cannot_be_shadowed() {
    let os = MockOs::new();
    serve_fs(&os, READY, &["Doom", "Status", "Notes"]);
    let mut p = SdkPlatform::connect(&os);
    let mut l = AppList::new();
    p.list_apps(&mut l);
    let names: Vec<_> = (0..l.len()).map(|i| l.get(i).unwrap()).collect();
    assert_eq!(names, [CORE_APPS[0], CORE_APPS[1], CORE_APPS[2], "Doom", "Notes"]);
}

#[test]
fn no_card_still_lists_the_core_apps() {
    let os = MockOs::new();
    serve_fs(&os, Card { present: false, mounted: false, read_only: false, capacity: 0 }, &["Doom"]);
    let mut p = SdkPlatform::connect(&os);
    let mut l = AppList::new();
    p.list_apps(&mut l);
    assert_eq!(l.len(), CORE_APPS.len());
    assert_eq!(p.status().sd, Sd::Missing);
}

#[test]
fn no_services_at_all_is_not_fatal() {
    let os = MockOs::base_only();
    let mut p = SdkPlatform::connect(&os);
    let mut l = AppList::new();
    p.list_apps(&mut l);
    assert_eq!(l.len(), CORE_APPS.len());
    let s = p.status();
    assert_eq!((s.sd, s.battery_pct), (Sd::Unavailable, None));
    assert_eq!(p.launch("Status"), Err(LaunchError::Denied));
}

#[test]
fn status_reads_card_and_battery() {
    let os = MockOs::new();
    serve_fs(&os, READY, &[]);
    serve_system(&os, 3750);
    let s = SdkPlatform::connect(&os).status();
    assert_eq!((s.sd, s.battery_pct), (Sd::Ready, Some(50)));
}

#[test]
fn launch_sends_a_spawn_and_maps_errors() {
    let os = MockOs::new();
    serve_proc(&os, Ok(7));
    let mut p = SdkPlatform::connect(&os);
    assert_eq!(p.launch("Settings"), Ok(7));
    assert_eq!(p.stop(7), Ok(()));
    assert_eq!(p.stop(8), Err(LaunchError::Other)); // the scripted kernel answers ENOSYS for a pid it does not know
    let os = MockOs::new();
    serve_proc(&os, Err(lichen_sdk::abi::err::ENOMEM));
    assert_eq!(SdkPlatform::connect(&os).launch("Settings"), Err(LaunchError::NoMemory));
    let os = MockOs::new();
    serve_proc(&os, Err(lichen_sdk::abi::err::ENOENT));
    assert_eq!(SdkPlatform::connect(&os).launch("Settings"), Err(LaunchError::NotFound));
}

#[test]
fn battery_percent_clamps() {
    assert_eq!(battery_percent(0), None);
    assert_eq!(battery_percent(3000), Some(0));
    assert_eq!(battery_percent(4200), Some(100));
    assert_eq!(battery_percent(4500), Some(100));
}

fn serve_state(os: &MockOs, answers: Vec<Result<proc::State, isize>>) {
    let mut answers = answers;
    answers.reverse();
    os.serve(id::PROC, move |_, bytes| {
        let (h, req) = msg::decode::<proc::Request>(bytes).unwrap();
        // the UI loop must never send WAIT: it would block for the child's life
        let proc::Request::State { pid } = req.unwrap() else { panic!("only STATE may be polled") };
        assert_eq!(pid, 5);
        match answers.pop().unwrap() {
            Ok(st) => reply(&h, &proc::Reply::State(st)),
            Err(code) => error(&h, code),
        }
    });
}

#[test]
fn poll_asks_state_and_reads_every_shape() {
    let os = MockOs::new();
    let killed = proc::State::Killed { reason: proc::EndReason::Fault };
    serve_state(
        &os,
        vec![
            Ok(proc::State::Running),
            Ok(proc::State::Exited { code: 0 }),
            Ok(proc::State::Exited { code: 3 }),
            Ok(killed),
            Err(lichen_sdk::abi::err::ENOENT),
        ],
    );
    let mut p = SdkPlatform::connect(&os);
    let got: Vec<_> = (0..5).map(|_| p.poll(5)).collect();
    assert_eq!(got, [Child::Running, Child::Exited, Child::Failed, Child::Failed, Child::Exited]);
}

#[test]
fn poll_without_a_state_op_is_unknown_not_an_end() {
    let os = MockOs::new();
    serve_state(&os, vec![Err(lichen_sdk::abi::err::ENOSYS), Err(lichen_sdk::abi::err::EAGAIN)]);
    let mut p = SdkPlatform::connect(&os);
    assert_eq!(p.poll(5), Child::Unknown);
    assert_eq!(p.poll(5), Child::Unknown);
}

#[test]
fn poll_with_a_nonsense_answer_is_broken() {
    let os = MockOs::new();
    // a reply of another op: the client refuses it as a protocol error
    os.serve(id::PROC, |_, bytes| {
        let (h, _) = msg::decode::<proc::Request>(bytes).unwrap();
        reply(&h, &proc::Reply::KillSent)
    });
    assert_eq!(SdkPlatform::connect(&os).poll(5), Child::Broken);
    // no process manager at all: unknown, never an end
    assert_eq!(SdkPlatform::connect(&MockOs::base_only()).poll(5), Child::Unknown);
}
