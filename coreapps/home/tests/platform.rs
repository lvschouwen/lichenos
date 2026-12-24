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

/// The record the scripted card holds for app `name`: none for a hand-placed app, else by the name's story.
fn record_of(name: &str) -> Option<Vec<u8>> {
    use lichen_sdk::abi::apprec::{AppRecord, Grants, Phase};
    use lichen_sdk::abi::manifest::Limits;
    let phase = match name {
        "fine" | "bg" => Phase::Installed,
        "half" => Phase::Installing,
        "gone" => Phase::Removed,
        _ => return None,
    };
    let r = AppRecord {
        phase,
        publisher: [1; 8],
        elf_len: 100,
        elf_sha256: [2; 32],
        grants: Grants {
            caps: if name == "bg" { lichen_sdk::abi::manifest::cap::BACKGROUND } else { 0 },
            services: 0,
            limits: Limits { heap_max: 1 << 20, shm_max: 1 << 18, handles: 16, cpu_permille: 500 },
            heap_block: 0,
        },
        floor: "1.0",
        version: "1.0",
        title: name,
    };
    let mut b = [0u8; lichen_sdk::abi::apprec::MAX_LEN];
    let n = r.encode(&mut b).unwrap();
    Some(b[..n].to_vec())
}

/// A card with `/sd/apps/<dir>/app.elf` (100 bytes; none for "gone") and the record `record_of` says.
fn serve_fs(os: &MockOs, card: Card, dirs: &'static [&'static str]) {
    let mut pos = 0;
    let mut open_files: Vec<(String, usize)> = Vec::new();
    os.serve(id::FS, move |_, bytes| {
        let (h, req) = msg::decode::<fs::Request>(bytes).unwrap();
        // the service's own rule: a path outside the `/sd` mount names nothing
        let app_of = |p: &str| p.strip_prefix("/sd/apps/").and_then(|r| r.split('/').next()).map(str::to_string);
        match req.unwrap() {
            fs::Request::Card => reply(&h, &fs::Reply::Card(card)),
            // what each name makes the storage service say instead of an answer
            fs::Request::Stat { path } if app_of(path).as_deref() == Some("stuck") => {
                error(&h, lichen_sdk::abi::err::ETIMEDOUT)
            }
            fs::Request::Stat { path } if app_of(path).as_deref() == Some("rotten") => {
                error(&h, lichen_sdk::abi::err::EIO)
            }
            fs::Request::Stat { path } if path.ends_with("/app.elf") && app_of(path).is_some_and(|a| a != "gone") => {
                reply(&h, &fs::Reply::Stat(fs::Stat { kind: FileKind::File, size: 100, mtime: 0 }))
            }
            fs::Request::Stat { path: "/sd/apps" } if card != PLAIN => {
                reply(&h, &fs::Reply::Stat(fs::Stat { kind: FileKind::Dir, size: 0, mtime: 0 }))
            }
            fs::Request::Stat { .. } => error(&h, lichen_sdk::abi::err::ENOENT),
            fs::Request::Open { path, flags } if flags & fs::open::DIR != 0 => {
                open_files.push((path.to_string(), 0));
                reply(&h, &fs::Reply::Opened { file: open_files.len() as u32 })
            }
            fs::Request::Open { path, .. } => match app_of(path).and_then(|a| record_of(&a)) {
                Some(_) if path.ends_with("/app.rec") => {
                    open_files.push((path.to_string(), 0));
                    reply(&h, &fs::Reply::Opened { file: open_files.len() as u32 })
                }
                _ => error(&h, lichen_sdk::abi::err::ENOENT),
            },
            fs::Request::Read { file, len } => {
                let (p, at) = &mut open_files[file as usize - 1];
                let rec = app_of(p).and_then(|a| record_of(&a)).unwrap_or_default();
                let end = (*at + len as usize).min(rec.len());
                let chunk = rec[*at..end].to_vec();
                *at = end;
                reply(&h, &fs::Reply::Data { data: &chunk })
            }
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
/// A card from the shop: it mounts, and has no system volume.
const PLAIN: Card = Card { capacity: 2 << 30, ..READY };

#[test]
fn core_apps_plus_sd_apps_and_a_core_name_cannot_be_shadowed() {
    let os = MockOs::new();
    serve_fs(&os, READY, &["doom", "Status", "notes", "fine", "half", "gone", "Hand Made"]);
    let mut p = SdkPlatform::connect(&os);
    let mut l = AppList::new();
    assert!(p.list_apps(&mut l));
    let names: Vec<_> = (0..l.len()).map(|i| l.get(i).unwrap()).collect();
    // torn ("half"), removed ("gone") and kernel-refused names ("Status", "Hand Made") are not offered; a signed app and a hand-placed one are
    assert_eq!(
        names,
        [
            CORE_APPS[0],
            CORE_APPS[1],
            CORE_APPS[2],
            CORE_APPS[3],
            CORE_APPS[4],
            CORE_APPS[5],
            CORE_APPS[6],
            CORE_APPS[7],
            "doom",
            "notes",
            "fine"
        ]
    );
}

#[test]
fn an_unreadable_app_is_left_out_and_a_silent_service_ends_the_list() {
    for (dirs, whole, card_apps) in
        [(&["doom", "rotten", "notes"] as &[_], true, 2), (&["doom", "stuck", "notes"], false, 1), (&[], true, 0)]
    {
        let os = MockOs::new();
        serve_fs(&os, READY, dirs);
        let mut p = SdkPlatform::connect(&os);
        let mut l = AppList::new();
        assert_eq!(p.list_apps(&mut l), whole, "{dirs:?}");
        assert_eq!(l.len(), CORE_APPS.len() + card_apps, "{dirs:?}");
    }
}

#[test]
fn no_card_still_lists_the_core_apps() {
    let os = MockOs::new();
    serve_fs(&os, Card { present: false, mounted: false, read_only: false, capacity: 0 }, &["doom"]);
    let mut p = SdkPlatform::connect(&os);
    let mut l = AppList::new();
    assert!(p.list_apps(&mut l), "no card is a whole answer");
    assert_eq!(l.len(), CORE_APPS.len());
    assert_eq!(p.status().sd, Sd::Missing);
}

#[test]
fn a_card_that_is_there_but_not_mounted_is_unreadable_not_missing() {
    let os = MockOs::new();
    serve_fs(&os, Card { present: true, mounted: false, read_only: false, capacity: 1 << 30 }, &[]);
    let mut p = SdkPlatform::connect(&os);
    let mut l = AppList::new();
    assert!(p.list_apps(&mut l));
    assert_eq!(l.len(), CORE_APPS.len(), "an unmounted card lists no card apps");
    assert_eq!(p.status().sd, Sd::Unreadable);
}

/// #985: "ready" would send the owner looking for what they did wrong.
#[test]
fn a_card_with_files_only_is_not_ready_for_apps() {
    let os = MockOs::new();
    serve_fs(&os, PLAIN, &[]);
    let mut p = SdkPlatform::connect(&os);
    let mut l = AppList::new();
    assert!(p.list_apps(&mut l), "a whole answer: it has none");
    assert_eq!(l.len(), CORE_APPS.len());
    assert_eq!(p.status().sd, Sd::Unprepared);
}

#[test]
fn no_services_at_all_is_not_fatal() {
    let os = MockOs::base_only();
    let mut p = SdkPlatform::connect(&os);
    let mut l = AppList::new();
    assert!(!p.list_apps(&mut l), "nobody answered");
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
    let os = MockOs::new();
    serve_proc(&os, Err(lichen_sdk::abi::err::EADDRINUSE));
    assert_eq!(SdkPlatform::connect(&os).launch("Settings"), Err(LaunchError::PlaceTaken));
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

#[test]
fn only_an_installed_app_that_holds_background_may_stay_running_behind_another() {
    let os = MockOs::new();
    serve_fs(&os, READY, &["fine", "bg", "half", "gone", "unregistered"]);
    let mut p = SdkPlatform::connect(&os);
    assert!(p.background_ok("bg"));
    assert!(!p.background_ok("fine"), "an app that never asked");
    assert!(!p.background_ok("half"), "a torn install");
    assert!(!p.background_ok("unregistered"), "no record, no approval");
    assert!(!p.background_ok("nobody"));
    for core in CORE_APPS {
        assert!(!p.background_ok(core), "{core}");
    }
    // no card service: nothing may stay behind
    let os = MockOs::new();
    assert!(!SdkPlatform::connect(&os).background_ok("bg"));
}

#[test]
fn the_notice_of_a_process_is_read_from_the_system_notices_and_other_pids_are_not_it() {
    let os = MockOs::new();
    os.serve(id::SYSTEM, |_, bytes| {
        let (h, req) = msg::decode::<system::Request>(bytes).unwrap();
        match req.unwrap() {
            system::Request::NotifyGet { index: 0 } => {
                reply(&h, &system::Reply::Notice(system::Notice { pid: 7, count: 2 }))
            }
            system::Request::NotifyGet { index: 1 } => {
                reply(&h, &system::Reply::Notice(system::Notice { pid: 9, count: 40 }))
            }
            system::Request::NotifyGet { .. } => error(&h, lichen_sdk::abi::err::ENOENT),
            _ => error(&h, lichen_sdk::abi::err::ENOSYS),
        }
    });
    let mut p = SdkPlatform::connect(&os);
    assert_eq!((p.notice(7), p.notice(9), p.notice(8)), (2, 40, 0));
    // a system service that refuses (no SHELL, an old kernel): no count, never an error
    let os = MockOs::new();
    os.serve(id::SYSTEM, |_, bytes| {
        let (h, _) = msg::decode::<system::Request>(bytes).unwrap();
        error(&h, lichen_sdk::abi::err::EPERM)
    });
    assert_eq!(SdkPlatform::connect(&os).notice(7), 0);
    assert_eq!(SdkPlatform::connect(&MockOs::new()).notice(7), 0);
}

#[test]
fn a_busy_card_slot_maps_to_busy_and_nothing_else_does() {
    let os = MockOs::new();
    os.serve(id::PROC, |_, bytes| {
        let (h, _) = msg::decode::<proc::Request>(bytes).unwrap();
        error(&h, lichen_sdk::abi::err::EBUSY)
    });
    assert_eq!(SdkPlatform::connect(&os).launch("x"), Err(LaunchError::Busy));
}

#[test]
fn status_reads_the_radios_from_the_system_service() {
    use lichen_home::platform::{LoraBar, WifiBar};
    use lichen_sdk::abi::svc::system::{Net, Radio, RadioState, WifiState};
    let os = MockOs::new();
    serve_fs(&os, READY, &[]);
    os.serve(id::SYSTEM, |_, bytes| {
        let (h, req) = msg::decode::<system::Request>(bytes).unwrap();
        match req.unwrap() {
            system::Request::NetStatus => {
                reply(&h, &system::Reply::Net(Net { wifi: WifiState::Connected, rssi: -58, has_ip: true }))
            }
            system::Request::RadioStatus => {
                reply(&h, &system::Reply::Radio(Radio { lora: RadioState::Rx, freq_khz: 868_000, airplane: false }))
            }
            _ => error(&h, lichen_sdk::abi::err::ENOSYS),
        }
    });
    let s = SdkPlatform::connect(&os).status();
    assert_eq!((s.radio.wifi, s.radio.lora), (Some(WifiBar::Connected(-58)), Some(LoraBar::On)));
    // airplane mode wins over the LoRa state
    os.serve(id::SYSTEM, |_, bytes| {
        let (h, req) = msg::decode::<system::Request>(bytes).unwrap();
        match req.unwrap() {
            system::Request::RadioStatus => {
                reply(&h, &system::Reply::Radio(Radio { lora: RadioState::Off, freq_khz: 0, airplane: true }))
            }
            _ => error(&h, lichen_sdk::abi::err::ENOTSUP),
        }
    });
    let s = SdkPlatform::connect(&os).status();
    assert_eq!((s.radio.wifi, s.radio.lora), (None, Some(LoraBar::Airplane)), "an unanswered part claims nothing");
}

/// #880: asked before a running app is stopped for `name`.
#[test]
fn only_a_whole_app_or_a_core_app_can_start() {
    let os = MockOs::new();
    serve_fs(&os, READY, &[]);
    let mut p = SdkPlatform::connect(&os);
    for (name, can) in [("fine", true), ("doom", true), (CORE_APPS[0], true), ("half", false), ("gone", false)] {
        assert_eq!(p.can_start(name), can, "{name}");
    }
}
