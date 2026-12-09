use super::*;

#[test]
fn the_c6_verbs_parse() {
    assert_eq!(parse("c6 info"), Ok(C6Cmd::Info));
    assert_eq!(parse("c6 write c6img"), Ok(C6Cmd::WriteC6img));
    assert_eq!(parse("c6 status"), Ok(C6Cmd::Status));
    assert_eq!(parse("c6 sdio"), Ok(C6Cmd::Sdio));
    assert_eq!(parse("c6 rom"), Ok(C6Cmd::Rom));
    assert_eq!(parse("c6 reset"), Ok(C6Cmd::Reset));
    assert_eq!(parse("c6 rom now"), Err(ParseError::ExtraArgs));
    assert_eq!(parse("c6 log 30"), Ok(C6Cmd::Log(30)));
    assert_eq!(parse("c6 log 120"), Ok(C6Cmd::Log(LOG_MAX_S)));
}

#[test]
fn the_log_window_is_bounded() {
    use ParseError::*;
    for (l, e) in [
        ("c6 log", MissingArg),
        ("c6 log 0", BadArg),
        ("c6 log 121", BadArg),
        ("c6 log x", BadArg),
        ("c6 log -1", BadArg),
        ("c6 log 30 more", ExtraArgs),
    ] {
        assert_eq!(parse(l), Err(e), "{l}");
    }
    // like every job but `status`, it waits for an idle bench (a ROM job owns UART1)
    let busy = State { busy: true, ..State::new() };
    assert_eq!(check(&C6Cmd::Log(30), &busy), Err("busy"));
    assert_eq!(check(&C6Cmd::Log(30), &State::new()), Ok(()));
}

#[test]
fn malformed_c6_lines_are_refused_with_a_reason() {
    use ParseError::*;
    let cases: [(&str, ParseError); 9] = [
        ("c6", MissingArg),
        ("c6 flash", UnknownCommand),
        ("c6 backup", UnknownCommand),
        ("c6 info now", ExtraArgs),
        ("c6 write", MissingArg),
        ("c6 write staged", BadSource),
        ("c6 write c6img now", ExtraArgs),
        ("c6  info", UnknownCommand),
        ("ver", UnknownCommand),
    ];
    for (l, e) in cases {
        assert_eq!(parse(l), Err(e), "{l}");
    }
    assert!(!is_c6("c6x info") && !is_c6("ver") && is_c6("c6") && is_c6("c6 info"));
}

#[test]
fn the_c6_grammar_does_not_touch_the_660_console() {
    // prod's console knows no c6 verb: its grammar and help text are unchanged by this module
    assert_eq!(crate::console::parse("c6 info", 9), Err(crate::console::ParseError::UnknownCommand));
}

#[test]
fn refusals_follow_the_rules() {
    let idle = State::new();
    let busy = State { busy: true, ..idle };
    let dirty = State { c6: C6State::Dirty, ..idle };
    let cases: [(C6Cmd, &State, Result<(), &str>); 8] = [
        (C6Cmd::Info, &idle, Ok(())),
        (C6Cmd::Info, &busy, Err("busy")),
        (C6Cmd::WriteC6img, &busy, Err("busy")),
        (C6Cmd::Sdio, &busy, Err("busy")),
        (C6Cmd::Status, &busy, Ok(())),
        (C6Cmd::Sdio, &dirty, Err("c6_dirty")),
        (C6Cmd::WriteC6img, &dirty, Ok(())),
        (C6Cmd::Info, &dirty, Ok(())),
    ];
    for (c, s, want) in cases {
        assert_eq!(check(&c, s), want, "{c:?} in {s:?}");
    }
}

#[test]
fn a_dirty_c6_is_released_only_by_a_write_that_verified() {
    use C6State::*;
    // (prev, writes, ok, job_dirty) -> after
    let cases = [
        (Running, false, true, false, Running),
        (Running, false, false, false, Running), // a failed read leaves the flash as it was
        (Dirty, false, true, false, Dirty),      // c6 info on a dirty C6: held
        (Dirty, false, false, false, Dirty),
        (Dirty, true, false, false, Dirty), // a write that failed before its first FLASH_BEGIN
        (Running, true, false, false, Running),
        (Running, true, false, true, Dirty), // a write that failed after an erase
        (Dirty, true, true, false, Running), // a write that verified
        (Rom, true, true, false, Running),
    ];
    for (prev, writes, ok, dirty, want) in cases {
        assert_eq!(after_rom(prev, writes, ok, dirty), want, "{prev:?} writes={writes} ok={ok} dirty={dirty}");
    }
}

#[test]
fn a_dirty_write_is_retried_at_most_three_times() {
    use C6State::*;
    assert!(retry_write(Dirty, 1));
    assert!(retry_write(Dirty, 2));
    assert!(!retry_write(Dirty, 3), "the third failure holds the C6 and fails");
    assert!(!retry_write(Running, 1), "a write refused before its first erase is not retried");
    assert!(!retry_write(Rom, 1));
    assert_eq!(WRITE_TRIES, 3);
}

#[test]
fn only_the_first_write_try_changes_the_rate() {
    // rev-720 M1: a retry after a dirty failure writes at the ROM's 115200, not at the rate that may have failed
    assert_eq!(write_baud(1), Some(WRITE_BAUD));
    assert_eq!(write_baud(2), None);
    assert_eq!(write_baud(3), None);
    assert_eq!(WRITE_BAUD, 921_600);
}

#[test]
fn a_rom_job_ends_in_one_decision() {
    use C6State::*;
    use EndAction::*;
    // (prev, writes, ok, job_dirty, tries) -> (after, action)
    let cases = [
        ((Running, false, true, false, 0), (Running, Release)), // info
        ((Dirty, false, true, false, 0), (Dirty, Hold)),        // info on a held C6
        ((Rom, true, true, false, 1), (Running, Release)),      // a write that verified
        ((Rom, true, false, true, 1), (Dirty, Retry)),          // dirty after try 1
        ((Dirty, true, false, true, 2), (Dirty, Retry)),
        ((Dirty, true, false, true, 3), (Dirty, Hold)), // the last try: held, FAIL
        ((Rom, true, false, false, 1), (Running, Release)), // refused before its first erase
        ((Dirty, true, false, false, 2), (Dirty, Retry)), // a retry that failed before erasing: still dirty
    ];
    for ((p, w, ok, d, t), want) in cases {
        assert_eq!(end_rom(p, w, ok, d, t), want, "{p:?} writes={w} ok={ok} dirty={d} try={t}");
    }
}
