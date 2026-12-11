use super::*;
extern crate std;
use std::vec;
use std::vec::Vec;

fn cmd(op: u16, p: &[u8]) -> Vec<u8> {
    let mut b = [0u8; 300];
    let n = encode_command(op, p, &mut b).unwrap();
    b[..n].to_vec()
}

#[test]
fn the_wire_layout_of_the_three_packet_kinds_is_pinned() {
    assert_eq!(cmd(opcode::RESET, &[]), [1, 0x03, 0x0C, 0]);
    assert_eq!(cmd(opcode::LE_SET_ADV_ENABLE, &[1]), [1, 0x0A, 0x20, 1, 1]);
    let mut b = [0u8; 16];
    let n = encode_acl(0x0042, 0b10, &[9, 8, 7], &mut b).unwrap();
    assert_eq!(&b[..n], [2, 0x42, 0x20, 3, 0, 9, 8, 7]);
    let n = encode_event(event::COMMAND_COMPLETE, &[1, 3, 0x0C, 0], &mut b).unwrap();
    assert_eq!(&b[..n], [4, 0x0E, 4, 1, 3, 0x0C, 0]);
}

#[test]
fn packets_round_trip() {
    assert_eq!(
        decode(&cmd(opcode::SET_EVENT_MASK, &EVENT_MASK)),
        Ok(Packet::Command { opcode: opcode::SET_EVENT_MASK, params: &EVENT_MASK })
    );
    let mut b = [0u8; 300];
    let n = encode_acl(0x0ABC, 0x3, &[1; 251], &mut b).unwrap();
    assert!(matches!(decode(&b[..n]), Ok(Packet::Acl { handle: 0x0ABC, flags: 3, data }) if data.len() == 251));
    let n = encode_event(event::LE_META, &[1, 2, 3], &mut b).unwrap();
    assert_eq!(decode(&b[..n]), Ok(Packet::Event { code: event::LE_META, params: &[1, 2, 3] }));
}

#[test]
fn a_length_that_does_not_match_the_payload_is_refused_whatever_the_kind() {
    assert_eq!(decode(&[]), Err(HciError::Empty));
    assert_eq!(decode(&[9, 0, 0]), Err(HciError::BadIndicator));
    assert_eq!(decode(&[IND_SCO, 0, 0, 0]), Err(HciError::BadIndicator), "no voice over this channel");
    for bad in [
        &[1u8][..],
        &[1, 3, 0x0C],
        &[1, 3, 0x0C, 1],
        &[1, 3, 0x0C, 0, 0],
        &[2, 0, 0, 1, 0],
        &[2, 1, 0, 0, 0, 5],
        &[4, 0x0E],
        &[4, 0x0E, 2, 1],
    ] {
        assert_eq!(decode(bad), Err(HciError::BadLength), "{bad:?}");
    }
    let mut big = vec![2u8, 0, 0, 252, 0];
    big.extend([0; 252]);
    assert_eq!(decode(&big), Err(HciError::Oversize));
}

#[test]
fn encoders_refuse_what_does_not_fit() {
    let mut b = [0u8; 8];
    assert_eq!(encode_command(1, &[0; 256], &mut [0; 300]), Err(HciError::Oversize));
    assert_eq!(encode_command(1, &[0; 5], &mut b), Err(HciError::Oversize), "buffer too small");
    assert_eq!(encode_acl(0x1000, 0, &[], &mut b), Err(HciError::Oversize));
    assert_eq!(encode_acl(1, 0x10, &[], &mut b), Err(HciError::Oversize));
    assert_eq!(encode_acl(1, 0, &[0; 252], &mut [0; 300]), Err(HciError::Oversize));
}

#[test]
fn command_complete_and_status_are_read_and_other_events_are_not_answers() {
    assert_eq!(
        answer(event::COMMAND_COMPLETE, &[1, 0x03, 0x0C, 0x00]),
        Ok(Some(Answer::Complete { opcode: opcode::RESET, status: 0, ret: &[] }))
    );
    assert_eq!(
        answer(event::COMMAND_STATUS, &[0x0C, 1, 0x0A, 0x20]),
        Ok(Some(Answer::Status { opcode: opcode::LE_SET_ADV_ENABLE, status: 0x0C }))
    );
    assert_eq!(answer(event::HARDWARE_ERROR, &[1]), Ok(None));
    assert_eq!(answer(event::COMMAND_COMPLETE, &[1, 3, 0x0C]), Err(HciError::Short));
    assert_eq!(answer(event::COMMAND_STATUS, &[0, 1, 2]), Err(HciError::Short));
}

#[test]
fn advertising_parameters_and_data_are_built_to_the_spec_layout() {
    let p = adv_params(0x00A0, 0x00F0, true);
    assert_eq!(&p[..6], &[0xA0, 0, 0xF0, 0, 0, 0]);
    assert_eq!(p[13], 7);
    assert_eq!(adv_params(0x20, 0x40, false)[4], 3);
    let d = adv_data(&[2, 1, 6, 4, 9, b'L', b'I', b'C']).unwrap();
    assert_eq!(d[0], 8);
    assert_eq!(&d[1..9], &[2, 1, 6, 4, 9, b'L', b'I', b'C']);
    assert!(d[9..].iter().all(|&b| b == 0));
    assert!(adv_data(&[0; 31]).is_some() && adv_data(&[0; 32]).is_none());
}

/// A mock controller: answers each command it is sent with Command Complete, from a table of statuses and return bytes.
struct Mock {
    status: Option<(u16, u8)>,
    wrong_opcode: bool,
    version: [u8; 8],
}

impl Mock {
    fn reply(&self, packet: &[u8]) -> Vec<u8> {
        let Ok(Packet::Command { opcode, .. }) = decode(packet) else { panic!("host sent a non-command") };
        let status = self.status.filter(|s| s.0 == opcode).map_or(0, |s| s.1);
        let mut ret = vec![status];
        if opcode == self::opcode::READ_LOCAL_VERSION && status == 0 {
            ret.extend(self.version);
        }
        let reported = if self.wrong_opcode { opcode ^ 1 } else { opcode };
        let mut params = vec![1u8];
        params.extend(reported.to_le_bytes());
        params.extend(ret);
        let mut out = [0u8; 64];
        let n = encode_event(event::COMMAND_COMPLETE, &params, &mut out).unwrap();
        out[..n].to_vec()
    }
}

fn drive(mock: &Mock) -> (Bringup, Vec<u16>) {
    let mut b = Bringup::new();
    let mut sent = vec![];
    while let Some((op, params)) = b.command() {
        sent.push(op);
        let mut buf = [0u8; 300];
        let n = encode_command(op, params, &mut buf).unwrap();
        let rep = mock.reply(&buf[..n]);
        let Ok(Packet::Event { code, params }) = decode(&rep) else { panic!() };
        match answer(code, params) {
            Ok(Some(a)) => b.on_answer(&a),
            _ => panic!("not an answer"),
        }
    }
    (b, sent)
}

const VERSION: [u8; 8] = [0x0D, 0x01, 0x00, 0x0D, 0x3A, 0x06, 0x02, 0x00];

#[test]
fn bring_up_runs_reset_version_and_both_masks_in_order() {
    let (b, sent) = drive(&Mock { status: None, wrong_opcode: false, version: VERSION });
    assert!(b.ready());
    assert_eq!(sent, [opcode::RESET, opcode::READ_LOCAL_VERSION, opcode::SET_EVENT_MASK, opcode::LE_SET_EVENT_MASK]);
    assert_eq!(
        b.version(),
        Some(Version {
            hci_version: 0x0D,
            hci_revision: 1,
            lmp_version: 0x0D,
            manufacturer: 0x063A,
            lmp_subversion: 2
        })
    );
}

#[test]
fn a_refusal_a_wrong_opcode_or_a_bad_version_stops_bring_up_where_it_happened() {
    let (b, sent) =
        drive(&Mock { status: Some((opcode::READ_LOCAL_VERSION, 0x01)), wrong_opcode: false, version: VERSION });
    assert_eq!(b.step(), Step::Failed(BringupError::Refused { opcode: opcode::READ_LOCAL_VERSION, status: 1 }));
    assert_eq!(sent.len(), 2);
    let (b, sent) = drive(&Mock { status: None, wrong_opcode: true, version: VERSION });
    assert_eq!((b.step(), sent.len()), (Step::Failed(BringupError::Unexpected), 1));
    // a Command Status instead of a Complete is not an answer to Reset
    let mut b = Bringup::new();
    b.on_answer(&Answer::Status { opcode: opcode::RESET, status: 0 });
    assert_eq!(b.step(), Step::Failed(BringupError::Unexpected));
    assert_eq!(b.command(), None);
    // the version reply is short
    let mut b = Bringup::new();
    b.on_answer(&Answer::Complete { opcode: opcode::RESET, status: 0, ret: &[] });
    b.on_answer(&Answer::Complete { opcode: opcode::READ_LOCAL_VERSION, status: 0, ret: &[1, 2, 3] });
    assert_eq!(b.step(), Step::Failed(BringupError::BadVersion));
}

#[test]
fn a_finished_or_failed_session_ignores_further_answers() {
    let (mut b, _) = drive(&Mock { status: None, wrong_opcode: false, version: VERSION });
    b.on_answer(&Answer::Complete { opcode: opcode::RESET, status: 5, ret: &[] });
    assert!(b.ready());
}

#[test]
fn nothing_panics_on_arbitrary_bytes() {
    // every short prefix of every indicator, and every second byte, through decode and answer
    for ind in 0..=255u8 {
        for second in 0..=255u8 {
            for tail in [&[][..], &[0u8][..], &[0, 0, 0][..], &[255; 8][..]] {
                let mut v = vec![ind, second];
                v.extend(tail);
                if let Ok(Packet::Event { code, params }) = decode(&v) {
                    let _ = answer(code, params);
                }
            }
        }
    }
}
