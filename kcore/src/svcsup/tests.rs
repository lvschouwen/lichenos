extern crate std;
use super::*;
use sha2::{Digest, Sha256};
use std::vec::Vec;

fn entry(name: &str, role: u8, svc: u16, window: u8, place: u8, restart: u8) -> [u8; crate::sysimg::ENTRY_LEN] {
    let mut e = [0u8; crate::sysimg::ENTRY_LEN];
    e[..name.len()].copy_from_slice(name.as_bytes());
    e[20..24].copy_from_slice(&4u32.to_le_bytes());
    e[24..56].copy_from_slice(&Sha256::digest(b"abcd"));
    (e[56], e[57]) = (role, place);
    e[58..60].copy_from_slice(&svc.to_le_bytes());
    (e[80], e[81]) = (restart, window);
    e
}

fn table(es: &[[u8; crate::sysimg::ENTRY_LEN]]) -> Vec<u8> {
    let mut t = Vec::new();
    t.extend_from_slice(&crate::sysimg::MAGIC);
    t.extend_from_slice(&1u16.to_le_bytes());
    t.extend_from_slice(&(es.len() as u16).to_le_bytes());
    t.extend_from_slice(&(crate::sysimg::ENTRY_LEN as u16).to_le_bytes());
    t.extend_from_slice(&[0, 0]);
    es.iter().for_each(|e| t.extend_from_slice(e));
    t
}

const ECHO: u16 = 6;
const FS: u16 = 3;

fn sup() -> (Supervisor, Vec<u8>) {
    let b = table(&[entry("app", 0, 0, 0, 0, 0), entry("echo", 1, ECHO, 1, 0, 1), entry("rogue", 1, FS, 1, 1, 1)]);
    let t = SysTable::parse(&b).unwrap();
    (Supervisor::new(&t), b)
}

#[test]
fn services_start_in_table_order_and_core_apps_are_not_supervised() {
    let (mut s, _b) = sup();
    assert_eq!(s.next(0), Some(Start { index: 4, entry: 1, place: 0, service: ECHO }));
    assert_eq!(s.next(0), Some(Start { index: 5, entry: 2, place: 1, service: FS }));
    assert_eq!(s.next(0), None);
    s.started(ECHO);
    assert!(s.running(ECHO) && !s.running(FS));
    assert_eq!(index_of(1), 5, "the ordinal, not the place");
}

#[test]
fn a_crash_loop_restarts_at_1_4_16_s_then_fails_and_the_other_service_is_untouched() {
    let (mut s, _b) = sup();
    s.next(0);
    s.next(0);
    s.started(ECHO);
    s.started(FS);
    let rogue = index_of(1);
    let mut now = 10;
    for wait in [1_000u64, 4_000, 16_000] {
        assert_eq!(s.ended(rogue, now), Ended::Restarting(FS));
        assert_eq!(s.due(), Some(now + wait));
        assert_eq!(s.next(now + wait - 1), None, "not before the backoff");
        assert_eq!(s.next(now + wait), Some(Start { index: 5, entry: 2, place: 1, service: FS }));
        s.started(FS);
        now += wait + 1;
    }
    assert_eq!(s.ended(rogue, now), Ended::Failed(FS));
    assert!(s.failed(FS) && !s.failed(ECHO));
    assert_eq!(s.next(u64::MAX), None);
    assert!(s.running(ECHO));
    assert_eq!(s.ended(index_of(3), now), Ended::Unknown);
}

#[test]
fn a_deferred_or_failed_start_is_told_apart() {
    let (mut s, _b) = sup();
    s.next(0);
    s.defer(ECHO, 20);
    assert_eq!(s.next(19), Some(Start { index: 5, entry: 2, place: 1, service: FS }), "the other service goes on");
    assert_eq!(s.next(20), Some(Start { index: 4, entry: 1, place: 0, service: ECHO }));
    assert_eq!(s.start_failed(ECHO, 20), Ended::Restarting(ECHO));
    assert_eq!(s.due(), Some(1_020));
}

#[test]
fn an_empty_table_supervises_nothing() {
    let b = table(&[]);
    let mut s = Supervisor::new(&SysTable::parse(&b).unwrap());
    assert_eq!(s.next(0), None);
    assert_eq!(s.due(), None);
    assert!(!s.failed(ECHO));
}
