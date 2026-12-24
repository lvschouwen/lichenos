//! The start-up and advertising against a scripted controller.
use super::*;

const VERSION: [u8; 9] = [0, 0x0C, 1, 0, 0x0D, 0xE5, 0x02, 9, 0];
const LE_READ_BUFFER_SIZE: u16 = 0x2002;

fn ok(op: u16) -> Vec<Vec<u8>> {
    vec![complete(op, &[0])]
}

/// The answers of a good start-up, with these buffer sizes.
fn start_up(acl_len: u16, acl_count: u8) -> Vec<Vec<Vec<u8>>> {
    let [l, h] = acl_len.to_le_bytes();
    vec![
        ok(opcode::RESET),
        vec![complete(opcode::READ_LOCAL_VERSION, &VERSION)],
        vec![complete(LE_READ_BUFFER_SIZE, &[0, l, h, acl_count])],
    ]
}

fn link(script: Vec<Vec<Vec<u8>>>) -> MockLink {
    let l = MockLink::with_credits(100);
    l.0.borrow_mut().script = script.into();
    l
}

/// A limit that ends after `n` looks at it.
async fn after(n: usize) {
    let mut left = n;
    core::future::poll_fn(|cx| {
        if left == 0 {
            return Poll::Ready(());
        }
        left -= 1;
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await
}

/// No limit: a wait that nothing ends shows as `drive` returning `None`.
fn never() -> impl Future<Output = ()> {
    core::future::pending()
}

fn start(l: &MockLink) -> Result<Session<&MockLink>, Error> {
    drive(Session::start(l, after(50))).expect("ends")
}

#[test]
fn the_start_up_asks_in_order_and_transmits_nothing() {
    let l = link(start_up(251, 12));
    let s = drive(Session::start(&l, never())).expect("no lost wake").unwrap();
    assert_eq!(l.sent(), [[1, 0x03, 0x0C, 0], [1, 0x01, 0x10, 0], [1, 0x02, 0x20, 0]]);
    let version =
        hci::Version { hci_version: 0x0C, hci_revision: 1, lmp_version: 0x0D, manufacturer: 0x02E5, lmp_subversion: 9 };
    assert_eq!(*s.info(), Info { version, acl_len: 251, acl_count: 12 });
}

#[test]
fn the_controllers_buffer_sizes_are_not_believed() {
    for (len, count) in [(0, 0), (0, 4), (26, 4), (251, 0)] {
        assert_eq!(start(&link(start_up(len, count))).err(), Some(Error::Buffers), "{len} x {count}");
    }
    let s = |len, count| *start(&link(start_up(len, count))).expect("starts").info();
    assert_eq!((s(27, 1).acl_len, s(27, 1).acl_count), (27, 1));
    assert_eq!(s(u16::MAX, 255).acl_len, hci::ACL_MAX, "never more than the link carries");
}

#[test]
fn advertising_goes_on_and_off_only_when_asked() {
    let mut script = start_up(251, 12);
    for op in [opcode::LE_SET_ADV_PARAMS, opcode::LE_SET_ADV_DATA, opcode::LE_SET_ADV_ENABLE, opcode::LE_SET_ADV_ENABLE]
    {
        script.push(ok(op));
    }
    let l = link(script);
    let mut s = start(&l).expect("starts");
    l.sent();
    let advert = Advert { interval: 0xA0, data: &[2, 1, 6] };
    assert_eq!(drive(s.advertise(&advert, never())), Some(Ok(())));
    let mut data = vec![1, 0x08, 0x20, 32];
    data.extend(hci::adv_data(advert.data).unwrap());
    let mut params = vec![1, 0x06, 0x20, 15];
    params.extend(hci::adv_params(0xA0, 0xA0, false));
    assert_eq!(l.sent(), [params, data, vec![1, 0x0A, 0x20, 1, 1]]);
    assert_eq!(drive(s.stop_advertising(never())), Some(Ok(())));
    assert_eq!(l.sent(), [[1, 0x0A, 0x20, 1, 0]]);
}

#[test]
fn an_advert_outside_the_limits_sends_nothing() {
    let l = link(start_up(251, 12));
    let mut s = start(&l).expect("starts");
    l.sent();
    for (interval, len) in [(0x1F, 3), (0x4001, 3), (0xA0, 32), (0xA0, 300)] {
        let data = vec![0; len];
        assert_eq!(drive(s.advertise(&Advert { interval, data: &data }, never())), Some(Err(Error::Advert)));
    }
    assert!(l.sent().is_empty());
}

#[test]
fn a_refused_command_ends_the_start_up() {
    let l = link(vec![ok(opcode::RESET), vec![complete(opcode::READ_LOCAL_VERSION, &[0x01])]]);
    let refused = bt_hci::param::Error::UNKNOWN_CMD;
    assert_eq!(start(&l).err(), Some(Error::Refused(refused)));
    assert_eq!(l.sent().len(), 2, "nothing after the refusal");
    assert_eq!(
        start(&link(vec![vec![vec![4, event::COMMAND_STATUS, 4, 1, 1, 0x03, 0x0C]]])).err(),
        Some(Error::Refused(refused))
    );
}

#[test]
fn a_bad_packet_during_the_start_up_ends_it_with_its_error() {
    for (bad, want) in [
        (vec![], Error::Packet(HciError::Empty)),
        (vec![4, event::COMMAND_COMPLETE, 4, 1], Error::Packet(HciError::BadLength)),
        (vec![4; 300], Error::Pipe(PipeError::Oversize)),
        (vec![9, 9, 9], Error::Packet(HciError::BadIndicator)),
        (vec![1, 0x03, 0x0C, 0], Error::Direction),
        (complete(opcode::RESET, &[0; 40]), Error::Answer(opcode::RESET)),
        (vec![4, event::HARDWARE_ERROR, 1, 0x42], Error::Hardware(0x42)),
        (vec![4, event::HARDWARE_ERROR, 0], Error::Content),
        (vec![2, 1, 0x20, 1, 0, 7], Error::Content),
    ] {
        assert_eq!(start(&link(vec![vec![bad.clone()]])).err(), Some(want), "{bad:?}");
    }
}

#[test]
fn no_wait_outlives_the_limit() {
    // silent from the first command, and silent halfway
    assert_eq!(start(&link(vec![])).err(), Some(Error::Timeout));
    assert_eq!(start(&link(vec![ok(opcode::RESET)])).err(), Some(Error::Timeout));
    // no credit on the link
    assert_eq!(start(&MockLink::with_credits(0)).err(), Some(Error::Timeout));
    // no command credit from the controller: its answer hands out none, and the next command may not go
    let mut none = complete(opcode::RESET, &[0]);
    none[3] = 0;
    let l = link(vec![vec![none]]);
    assert_eq!(start(&l).err(), Some(Error::Timeout));
    assert_eq!(l.sent().len(), 1);
    // talking without end: events nobody asked for, credits, and answers to a command that is not waiting
    for flood in [vec![4, 0xFF, 1, 0], complete(0, &[]), complete(opcode::LE_SET_ADV_DATA, &[0])] {
        let l = link(vec![]);
        l.0.borrow_mut().flood = Some(flood.clone());
        assert_eq!(start(&l).err(), Some(Error::Timeout), "{flood:?}");
    }
}

#[test]
fn a_late_answer_does_not_pass_for_the_next_one() {
    // the answer to an earlier session's command arrives first
    let mut script = start_up(251, 12);
    script[0].insert(0, complete(LE_READ_BUFFER_SIZE, &[0, 27, 0, 1]));
    assert_eq!(start(&link(script)).expect("starts").info().acl_count, 12);
}

#[test]
fn what_an_earlier_start_left_in_the_channel_is_dropped_before_the_reset() {
    // the late answer to a Reset: taken for the new one's, the next command would reach a controller that is still resetting
    let l = link(vec![]);
    l.deliver(&complete(opcode::RESET, &[0]));
    assert_eq!(start(&l).err(), Some(Error::Timeout));
    assert_eq!(l.sent(), [[1, 0x03, 0x0C, 0]], "nothing follows a Reset without an answer");
    // whatever else it was, it says nothing about this start
    for old in [complete(opcode::RESET, &[0x0C]), vec![4, event::HARDWARE_ERROR, 1, 3], vec![9, 9], vec![4; 300]] {
        let l = link(start_up(251, 12));
        (0..40).for_each(|_| l.deliver(&old));
        assert!(start(&l).is_ok(), "{old:?}");
    }
    let l = link(start_up(251, 12));
    l.0.borrow_mut().down = true;
    assert_eq!(start(&l).err(), Some(Error::Pipe(PipeError::Down)));
}

#[test]
fn a_command_credit_that_comes_by_itself_counts() {
    // the answer to the Reset hands out no credit; it follows as Command Complete, or as Command Status, for opcode 0
    let by_status = vec![4, event::COMMAND_STATUS, 4, 0, 1, 0, 0];
    for credit in [complete(0, &[]), by_status] {
        let mut script = start_up(251, 12);
        script[0][0][3] = 0;
        script[0].push(credit.clone());
        assert!(start(&link(script)).is_ok(), "{credit:?}");
    }
}

#[test]
fn a_start_after_a_timeout_begins_with_a_reset() {
    let l = link(vec![]);
    assert_eq!(start(&l).err(), Some(Error::Timeout));
    l.sent();
    l.0.borrow_mut().script = start_up(251, 12).into();
    assert!(start(&l).is_ok());
    assert_eq!(l.sent()[0], [1, 0x03, 0x0C, 0]);
}

#[test]
fn watch_drops_events_and_ends_on_a_hardware_error_or_a_closed_channel() {
    let l = link(start_up(251, 12));
    let mut s = start(&l).expect("starts");
    l.deliver(&[4, 0xFF, 1, 0]);
    assert_eq!(drive(s.watch()), None, "waits on, woken by the next packet");
    l.deliver(&[4, event::HARDWARE_ERROR, 1, 3]);
    assert_eq!(drive(s.watch()), Some(Error::Hardware(3)));
    l.0.borrow_mut().down = true;
    assert_eq!(drive(s.watch()), Some(Error::Pipe(PipeError::Down)));
}
