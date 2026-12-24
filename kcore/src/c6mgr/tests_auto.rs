//! The repair from the card (#938): once per boot, on c6rec only, the GOOD gate waiting for it, on the A/B model.
extern crate std;
use super::sim::*;
use super::*;
use crate::c6gate::{Closed, Gate};

const MAX: usize = 200;

/// A boot of P4 slot a whose C6 slot A holds c6rec: the boot check comes to rest on it. `armed`: a kernel with the card.
fn on_rescue(trial: bool, armed: bool) -> (Sim, Manager) {
    let mut s = Sim::new(Cell::Whole(R), Cell::Whole(O), Some(0), 0);
    s.p4_trial = trial;
    s.new_boot();
    let mut m = Manager::new(s.record());
    if armed {
        m.arm_auto();
    }
    let a = s.start(&mut m);
    assert_eq!(drive(&mut m, &mut s, a, MAX), Action::Idle);
    assert!(m.diag().rescue);
    (s, m)
}

#[test]
fn on_c6rec_the_repair_comes_once_and_puts_the_pair_back() {
    let (mut s, mut m) = on_rescue(true, true);
    assert_eq!(m.gate(), Gate::Wait, "the trial's gate waits for the repair");
    assert_eq!(m.auto_repair(), Some(Ok(T)), "the first rest on c6rec: the working pair's own image");
    let t = target_fw(0, T);
    assert_eq!(m.auto_repair(), None, "once");
    assert_eq!(m.gate(), Gate::Wait, "still waiting while it runs");
    let a = m.install(t).unwrap();
    assert_eq!(drive(&mut m, &mut s, a, MAX), Action::Idle);
    m.auto_over();
    assert_eq!(s.slots, [Cell::Whole(T), Cell::Whole(O)]);
    let d = m.diag();
    assert_eq!((d.up, d.rescue, d.state, m.on_recovery()), (Up::Done, false, State::Running, None));
    assert_eq!(m.gate(), Gate::Open, "the pair proved itself after the repair");
    assert_eq!(m.auto_repair(), None);
}

/// Missing files or bundles that do not match, in every source (#984): no install began, the C6 stays on c6rec and the
/// gate closes on it after the last; nothing comes again this boot.
#[test]
fn a_repair_that_never_began_leaves_c6rec_and_does_not_retry() {
    let (mut s, mut m) = on_rescue(true, true);
    let writes = s.boot_writes.len();
    for from in [RepairSource::Slot, RepairSource::System, RepairSource::Update] {
        assert_eq!((m.auto_due(), m.gate(), m.on_recovery()), (Some(from), Gate::Wait, Some(Recovery::Repairing)));
        assert!(matches!(m.auto_repair(), Some(Ok(_))));
        assert_eq!((m.auto_repair(), m.auto_due(), m.gate()), (None, None, Gate::Wait), "one at a time");
        m.auto_over(); // the kernel's end: `sd_read`, `fw_id`, `kernel`, ...
    }
    // a trial start of the P4 that can no longer be confirmed: a restart goes back to the pair before it
    assert_eq!((m.gate(), m.on_recovery()), (Gate::Closed(Closed::Rescue), Some(Recovery::Held)));
    assert_eq!(m.auto_repair(), None, "no second try this boot");
    assert_eq!((s.boot_writes.len(), m.diag().rescue), (writes, true));
    // the next boot tries once more
    s.new_boot();
    let mut m = Manager::new(s.record());
    m.arm_auto();
    let a = s.start(&mut m);
    drive(&mut m, &mut s, a, MAX);
    assert!(matches!(m.auto_repair(), Some(Ok(_))));
}

#[test]
fn without_the_card_or_off_c6rec_nothing_changes() {
    // an image without fs: the gate closes on c6rec at once, as before #938
    let (_, mut m) = on_rescue(true, false);
    assert_eq!(m.gate(), Gate::Closed(Closed::Rescue));
    assert_eq!(m.auto_repair(), None);
    // a working pair on its own image: nothing to repair, the gate as before
    let mut s = Sim::new(Cell::Whole(T), Cell::Whole(O), Some(0), 0);
    s.new_boot();
    let mut m = Manager::new(s.record());
    m.arm_auto();
    let a = s.start(&mut m);
    drive(&mut m, &mut s, a, MAX);
    assert_eq!((m.auto_repair(), m.diag().rescue), (None, false));
    // armed before the boot check is at rest: not yet
    let mut s = Sim::new(Cell::Whole(R), Cell::Whole(O), Some(0), 0);
    s.new_boot();
    let mut m = Manager::new(s.record());
    m.arm_auto();
    assert_eq!(m.auto_repair(), None, "the boot check has not run");
    let a = s.start(&mut m);
    drive(&mut m, &mut s, a, MAX);
    assert!(matches!(m.auto_repair(), Some(Ok(_))), "and at rest it comes");
}

#[test]
fn the_card_path_names_the_fw_id() {
    assert_eq!(&card_path(0xcf56_7b09), b"/sys/c6/cf567b09.c6img");
    assert_eq!(&card_path(0), b"/sys/c6/00000000.c6img");
    assert_eq!(&card_path(u32::MAX), b"/sys/c6/ffffffff.c6img");
    let p = card_path(0x0123_abcd);
    let p = core::str::from_utf8(&p).unwrap();
    assert_eq!(crate::jobpath::path_ok(p), Ok(p), "a path the storage jobs take");
    assert_eq!(p.len(), CARD_PATH_LEN);
}

/// review-938 HIGH-1: a card repair that fails past its erase (here a write that does not verify) is held for the boot;
/// once its tries are used up, the next boot puts c6rec back, releases the C6 onto it and does not try the card again
/// for that fw_id, its gate closing at once. A verified repair (`c6up`) clears the mark.
#[test]
fn a_card_repair_that_used_up_its_tries_is_not_tried_again() {
    let (mut s, mut m) = on_rescue(true, true);
    let t = target_fw(0, m.auto_repair().unwrap().unwrap());
    s.write_fail_left = 1;
    let a = m.install(t).unwrap();
    assert_eq!(drive(&mut m, &mut s, a, MAX), Action::Hold);
    m.auto_over();
    assert_eq!((m.diag().state, s.slots[0]), (State::Held, Cell::Torn));
    assert_eq!(m.on_recovery(), Some(Recovery::Held), "a person is told to restart");
    assert_eq!(tries(&s), Some((T, 1)), "counted before the erase");
    for _ in 1..SESSIONS_PER_FW {
        assert!(boot_repair(&mut s, Card::Fails("md5")));
    }
    // the next boot, of the pair that is GOOD: c6rec back in the slot and released, the mark kept, no card repair
    s.p4_trial = false;
    s.new_boot();
    let mut m = Manager::new(s.record());
    m.arm_auto();
    let a = s.start(&mut m);
    assert_eq!(drive(&mut m, &mut s, a, MAX), Action::Idle);
    assert_eq!((running(&s), m.diag().rescue), (Some((R, 0)), true), "released onto c6rec");
    assert_eq!(tries(&s), Some((T, SESSIONS_PER_FW)), "the boot's c6rec session keeps the mark");
    assert_eq!(m.gate(), Gate::Closed(Closed::Rescue), "nothing to wait for");
    assert_eq!((m.on_recovery(), m.install_slot(true)), (Some(Recovery::Stays), Ok(1)), "an update still helps (#988)");
    assert_eq!(m.auto_repair(), Some(Err("card_failed")));
    assert_eq!((m.auto_repair(), m.on_recovery()), (None, Some(Recovery::Stays)), "said once");
    // a repair by hand that verifies clears the mark, and a later boot may use the card again
    let a = m.install(t).unwrap();
    assert_eq!(drive(&mut m, &mut s, a, MAX), Action::Idle);
    assert_eq!((running(&s), m.diag().up), (Some((T, 0)), Up::Done));
    assert_eq!(tries(&s), None);
}

/// A `c6up` that fails before its erase does not give a blocked card another go.
#[test]
fn a_manual_repair_that_failed_early_keeps_the_card_blocked() {
    let mut s = torn_pair();
    for _ in 0..SESSIONS_PER_FW {
        assert!(boot_repair(&mut s, Card::Fails("md5")));
    }
    s.new_boot();
    let mut m = Manager::new(s.record());
    let a = s.start(&mut m);
    drive(&mut m, &mut s, a, MAX);
    s.rom_fail_left = 2;
    let a = m.install(target_fw(0, T)).unwrap();
    drive(&mut m, &mut s, a, MAX);
    assert_eq!((m.diag().up, tries(&s)), (Up::Failed, Some((T, SESSIONS_PER_FW))));
}

/// A card repair that ends before its erase (a ROM that never answers) changed nothing on the C6: no mark, so the
/// next boot may try the card again.
#[test]
fn a_card_repair_that_ended_before_its_erase_leaves_no_mark() {
    let (mut s, mut m) = on_rescue(true, true);
    let t = target_fw(0, m.auto_repair().unwrap().unwrap());
    s.rom_fail_left = 2;
    let a = m.install(t).unwrap();
    assert_eq!(drive(&mut m, &mut s, a, MAX), Action::Idle);
    m.auto_over();
    assert_eq!((m.diag().up_reason, running(&s)), (Some("sync"), Some((R, 0))));
    assert_eq!(tries(&s), None);
    // a record write that fails: nothing erased, no mark in memory either (a later record would persist it)
    let (mut s, mut m) = on_rescue(true, true);
    let t = target_fw(0, m.auto_repair().unwrap().unwrap());
    s.record_fail = true;
    let a = m.install(t).unwrap();
    drive(&mut m, &mut s, a, MAX);
    m.auto_over();
    assert_eq!(m.diag().up_reason, Some("record"));
    s.record_fail = false;
    let a = m.install(t).unwrap();
    assert!(matches!(a, Action::WriteRecord { record, .. } if record.card_tries.is_none()), "{a:?}");
}

fn tries(s: &Sim) -> Option<(u32, u8)> {
    s.record().and_then(|(_, r)| r.card_tries)
}

/// How a boot's card repair goes: it succeeds, its stream fails with a reason, or the power is cut in the stream.
#[derive(Clone, Copy, Debug)]
enum Card {
    Good,
    Fails(&'static str),
    Cut,
}

/// One boot: the boot check (which must end with c6rec or the pair released), then the card repair if it comes. True
/// when the card was tried (the slot erased).
fn boot_repair(s: &mut Sim, card: Card) -> bool {
    s.new_boot();
    let mut m = Manager::new(s.record());
    m.arm_auto();
    let a = s.start(&mut m);
    assert_eq!(drive(&mut m, s, a, MAX), Action::Idle);
    assert_eq!((running(s), m.diag().rescue), (Some((R, 0)), true), "{card:?}: on c6rec");
    let t = match m.auto_repair() {
        Some(Ok(fw)) => target_fw(0, fw),
        r => {
            assert_eq!(r, Some(Err("card_failed")), "{card:?}");
            return false;
        }
    };
    let mut a = m.install(t).unwrap();
    match card {
        Card::Cut => {
            while !matches!(a, Action::Stream(_)) {
                let ev = s.exec(a).unwrap();
                a = m.next(ev);
            }
            s.partial(a);
        }
        Card::Fails(why) => {
            (s.write_fail_left, s.stream_err) = (1, why);
            assert_eq!(drive(&mut m, s, a, MAX), Action::Hold);
        }
        Card::Good => assert_eq!(drive(&mut m, s, a, MAX), Action::Idle),
    }
    true
}

/// The C6 stages a card repair starts from: the pair's own, and c6rec's (the repair then rewrites it after the kernel).
const STAGES: [u8; 2] = [STAGE_OK, STAGE_REC];

fn torn_pair() -> Sim {
    staged(STAGE_OK)
}

fn staged(stage: u8) -> Sim {
    let mut s = Sim::new(Cell::Whole(R), Cell::Whole(O), Some(0), 0);
    s.stage = Cell::Whole(u32::from(stage));
    s
}

/// review-938b M2: no single failure past the erase (a cut, a read error, a timeout, a bad write) blocks the card: the
/// next boot tries again, up to `SESSIONS_PER_FW` tries of one fw_id, then never again. Each boot in between ends on
/// c6rec.
#[test]
fn a_cut_or_a_read_error_retries_and_a_bad_card_cannot_loop() {
    let fails = [
        Card::Cut,
        Card::Fails("sd_read"),
        Card::Fails("sd_timeout"),
        Card::Fails("rom_timeout"),
        Card::Fails("short"),
        // the pre-read matched this file, so a content failure past the erase is a glitch too (review-938b-delta M1)
        Card::Fails("md5"),
        Card::Fails("part_crc"),
        Card::Fails("part_changed"),
    ];
    for (card, stage) in fails.into_iter().flat_map(|c| STAGES.map(|s| (c, s))) {
        let mut s = staged(stage);
        for n in 1..=SESSIONS_PER_FW {
            assert!(boot_repair(&mut s, card), "{card:?}: try {n}");
            assert_eq!(tries(&s), Some((T, n)), "{card:?}");
        }
        for _ in 0..5 {
            assert!(!boot_repair(&mut s, card), "{card:?}: no erase after the bound");
        }
        // and one that goes well before the bound drops the count
        let mut s = staged(stage);
        assert!(boot_repair(&mut s, card));
        assert!(boot_repair(&mut s, Card::Good));
        assert_eq!((tries(&s), s.slots[0]), (None, Cell::Whole(T)), "{card:?}");
    }
}

/// review-938b-delta L1: the kernel reached its slot and the stage write failed, or the power was cut in it. The next
/// boot's check finds the pair good and drops the count: a later loss of that slot has every try again.
#[test]
fn a_pair_the_boot_check_finds_good_drops_the_cards_tries() {
    for power_cut in [false, true] {
        let mut s = staged(STAGE_REC);
        s.new_boot();
        let mut m = Manager::new(s.record());
        m.arm_auto();
        let a = s.start(&mut m);
        drive(&mut m, &mut s, a, MAX);
        let t = target_fw(0, m.auto_repair().unwrap().unwrap());
        let mut a = m.install(t).unwrap();
        while !matches!(a, Action::WriteStage { .. }) {
            let ev = s.exec(a).unwrap();
            a = m.next(ev);
        }
        if power_cut {
            s.partial(a);
        } else {
            s.write_fail_left = 1;
            assert_eq!(drive(&mut m, &mut s, a, MAX), Action::Hold);
        }
        assert_eq!(tries(&s), Some((T, 1)));
        s.new_boot();
        let mut m = Manager::new(s.record());
        m.arm_auto();
        let a = s.start(&mut m);
        assert_eq!(drive(&mut m, &mut s, a, MAX), Action::Idle);
        assert_eq!((running(&s), m.diag().rescue, tries(&s)), (Some((T, 0)), false, None), "cut {power_cut}");
    }
}

/// review-938b-delta L2: the stage is written but reads back wrong. The C6 is held with the try counted, and the next
/// boot puts a working C6 back and may try the card again.
#[test]
fn a_stage_that_reads_back_wrong_is_held_and_counted() {
    let mut s = staged(STAGE_REC);
    s.new_boot();
    let mut m = Manager::new(s.record());
    m.arm_auto();
    let a = s.start(&mut m);
    drive(&mut m, &mut s, a, MAX);
    let t = target_fw(0, m.auto_repair().unwrap().unwrap());
    let mut a = m.install(t).unwrap();
    while !matches!(a, Action::WriteStage { .. }) {
        let ev = s.exec(a).unwrap();
        a = m.next(ev);
    }
    let ev = s.exec(a).unwrap();
    a = m.next(ev);
    assert_eq!(a, Action::Md5(t.stage));
    s.stage = Cell::Torn; // the write reported success
    assert_eq!(drive(&mut m, &mut s, a, MAX), Action::Hold);
    m.auto_over();
    assert_eq!((m.diag().up, m.diag().up_reason), (Up::Failed, Some("stage_md5")));
    assert_eq!(tries(&s), Some((T, 1)));
    assert!(s.record().is_some_and(|(_, r)| r.installing()), "the record stays set for the next boot");
    s.new_boot();
    let mut m = Manager::new(s.record());
    m.arm_auto();
    let a = s.start(&mut m);
    assert_eq!(drive(&mut m, &mut s, a, MAX), Action::Idle);
    assert!(matches!(s.stage, Cell::Whole(_)), "{:?}", s.stage);
    assert!(running(&s).is_some());
}

/// A power cut at every action of the repairing boot, the stream failing or not: the next boots
/// converge on c6rec or the pair, the record not installing, and the card is never tried more than the bound.
#[test]
fn a_cut_at_any_step_of_the_card_repair_converges() {
    for (bad, stage) in [None, Some("md5")].into_iter().flat_map(|b| STAGES.map(|s| (b, s))) {
        for cut in 0.. {
            let mut s = staged(stage);
            s.new_boot();
            let mut m = Manager::new(s.record());
            m.arm_auto();
            let a = s.start(&mut m);
            drive(&mut m, &mut s, a, MAX);
            let t = target_fw(0, m.auto_repair().unwrap().unwrap());
            if let Some(why) = bad {
                (s.write_fail_left, s.stream_err) = (1, why);
            }
            let mut a = m.install(t).unwrap();
            let mut n = 0;
            while n < cut {
                let Some(ev) = s.exec(a) else { break };
                a = m.next(ev);
                n += 1;
            }
            let over = n < cut;
            if !over {
                s.partial(a);
            }
            // the cut boot's own erase counts against the bound too
            let first = u8::from(s.slots[0] != Cell::Whole(R));
            (s.write_fail_left, s.stream_err) = (0, "md5");
            let mut erases = 0;
            for _ in 0..6 {
                s.new_boot();
                let mut m = Manager::new(s.record());
                m.arm_auto();
                let a = s.start(&mut m);
                assert_eq!(drive(&mut m, &mut s, a, MAX), Action::Idle, "{bad:?} cut {cut}");
                if let Some(Ok(fw)) = m.auto_repair() {
                    erases += 1;
                    if let Some(why) = bad {
                        (s.write_fail_left, s.stream_err) = (1, why);
                    }
                    let a = m.install(target_fw(0, fw)).unwrap();
                    drive(&mut m, &mut s, a, MAX);
                }
            }
            s.new_boot();
            let mut m = Manager::new(s.record());
            let a = s.start(&mut m);
            assert_eq!(drive(&mut m, &mut s, a, MAX), Action::Idle, "{bad:?} cut {cut}");
            let fw = running(&s).map(|(fw, _)| fw);
            assert!(fw == Some(R) || (bad.is_none() && fw == Some(T)), "{bad:?} cut {cut}: {fw:?}");
            assert!(s.record().is_none_or(|(_, r)| !r.installing()), "{bad:?} cut {cut}");
            assert!(first + erases <= SESSIONS_PER_FW, "{bad:?} cut {cut}: {first} + {erases} erases");
            if over {
                break;
            }
        }
    }
}

fn running(s: &Sim) -> Option<(u32, u8)> {
    match s.mode {
        Mode::Running { fw, slot } => Some((fw, slot)),
        _ => None,
    }
}
