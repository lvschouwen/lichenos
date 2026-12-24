use super::*;
use bt_hci::cmd::controller_baseband::Reset;
use bt_hci::cmd::info::ReadLocalVersionInformation;
use bt_hci::cmd::le::LeSetAdvData;
use bt_hci::controller::{Controller, ControllerCmdSync, ExternalController};
use bt_hci::data::{AclBroadcastFlag, AclPacket, AclPacketBoundary};
use bt_hci::param::ConnHandle;
use bt_hci::transport::Transport;
use bt_hci::ControllerToHostPacket;
use core::future::Future;
use core::pin::{pin, Pin};
use core::task::{Context, Poll, Waker};
use lichen_link::hci::{self, event, opcode};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::Wake;
use std::vec;
use std::vec::Vec;

mod session;

/// The link's HCI channel in memory: payloads each way, credits for ours, the wakers a real session would keep.
#[derive(Default)]
struct Mock {
    to_host: VecDeque<Vec<u8>>,
    to_controller: Vec<Vec<u8>>,
    credits: usize,
    down: bool,
    /// Per command sent, what the controller sends back.
    script: VecDeque<Vec<Vec<u8>>>,
    /// What the controller sends whenever nothing else is waiting: a controller that never stops.
    flood: Option<Vec<u8>>,
    reader: Option<Waker>,
    writer: Option<Waker>,
}

#[derive(Default)]
struct MockLink(RefCell<Mock>);

impl MockLink {
    fn with_credits(credits: usize) -> Self {
        MockLink(RefCell::new(Mock { credits, ..Mock::default() }))
    }
    fn deliver(&self, payload: &[u8]) {
        let mut m = self.0.borrow_mut();
        m.to_host.push_back(payload.to_vec());
        if let Some(w) = m.reader.take() {
            w.wake()
        }
    }
    fn grant(&self, n: usize) {
        let mut m = self.0.borrow_mut();
        m.credits += n;
        if let Some(w) = m.writer.take() {
            w.wake()
        }
    }
    fn sent(&self) -> Vec<Vec<u8>> {
        core::mem::take(&mut self.0.borrow_mut().to_controller)
    }
}

impl Pipe for &MockLink {
    fn poll_recv(&self, cx: &mut Context<'_>, out: &mut [u8]) -> Poll<Result<usize, PipeError>> {
        let mut m = self.0.borrow_mut();
        if m.down {
            return Poll::Ready(Err(PipeError::Down));
        }
        let next = m.to_host.pop_front().or_else(|| m.flood.clone());
        let Some(p) = next else {
            m.reader = Some(cx.waker().clone());
            return Poll::Pending;
        };
        let Some(dst) = out.get_mut(..p.len()) else { return Poll::Ready(Err(PipeError::Oversize)) };
        dst.copy_from_slice(&p);
        Poll::Ready(Ok(p.len()))
    }
    fn poll_send(&self, cx: &mut Context<'_>, payload: &[u8]) -> Poll<Result<(), PipeError>> {
        let mut m = self.0.borrow_mut();
        if m.down {
            return Poll::Ready(Err(PipeError::Down));
        }
        if m.credits == 0 {
            m.writer = Some(cx.waker().clone());
            return Poll::Pending;
        }
        m.credits -= 1;
        m.to_controller.push(payload.to_vec());
        let answers = m.script.pop_front().unwrap_or_default();
        m.to_host.extend(answers);
        if let Some(w) = m.reader.take() {
            w.wake()
        }
        Poll::Ready(Ok(()))
    }
}

struct Count(AtomicUsize);
impl Wake for Count {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

fn poll<F: Future>(f: Pin<&mut F>) -> Poll<F::Output> {
    f.poll(&mut Context::from_waker(Waker::noop()))
}

fn ready<F: Future>(f: F) -> F::Output {
    match poll(pin!(f)) {
        Poll::Ready(v) => v,
        Poll::Pending => panic!("still waiting"),
    }
}

/// Polls as an executor does, again only after a wake; `None`: it waits and nobody will wake it.
fn drive<F: Future>(f: F) -> Option<F::Output> {
    let woken = Arc::new(Count(AtomicUsize::new(0)));
    let waker = Waker::from(woken.clone());
    let mut f = pin!(f);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut Context::from_waker(&waker)) {
            return Some(v);
        }
        if woken.0.swap(0, Ordering::Relaxed) == 0 {
            return None;
        }
    }
}

fn complete(op: u16, ret: &[u8]) -> Vec<u8> {
    let mut params = vec![1, op as u8, (op >> 8) as u8];
    params.extend(ret);
    let mut b = [0u8; 300];
    let n = hci::encode_event(event::COMMAND_COMPLETE, &params, &mut b).unwrap();
    b[..n].to_vec()
}

/// Runs a command on the external controller while its reader is polled, answering it with `answer`.
fn exec<C>(link: &MockLink, c: &ExternalController<HciTransport<&MockLink>, 4>, cmd: C, answer: &[u8]) -> C::Return
where
    C: bt_hci::cmd::SyncCmd,
    C::Return: bt_hci::FixedSizeValue + core::fmt::Debug,
{
    let mut run = pin!(c.exec(&cmd));
    assert!(poll(run.as_mut()).is_pending(), "no answer yet");
    link.deliver(answer);
    let mut buf = c.alloc_buf().unwrap();
    assert!(poll(pin!(c.read(&mut buf))).is_pending(), "the controller keeps the answer to a command for itself");
    match poll(run.as_mut()) {
        Poll::Ready(r) => r.unwrap(),
        Poll::Pending => panic!("the answer did not reach the command"),
    }
}

#[test]
fn bt_hci_brings_the_controller_up_over_the_link() {
    let link = MockLink::with_credits(8);
    let c = ExternalController::<_, 4>::new(HciTransport::new(&link));
    assert!(link.sent().is_empty(), "making the transport sends nothing");

    exec(&link, &c, Reset::new(), &complete(opcode::RESET, &[0]));
    assert_eq!(link.sent(), [vec![1, 0x03, 0x0C, 0]]);

    let v = exec(
        &link,
        &c,
        ReadLocalVersionInformation::new(),
        &complete(opcode::READ_LOCAL_VERSION, &[0, 0x0C, 1, 0, 0x0C, 0xE5, 0x02, 9, 0]),
    );
    assert_eq!(link.sent(), [vec![1, 0x01, 0x10, 0]]);
    assert_eq!((v.company_identifier, v.lmp_subversion), (0x02E5, 9));

    exec(&link, &c, LeSetAdvData::new(3, [7; 31]), &complete(opcode::LE_SET_ADV_DATA, &[0]));
    let mut want = vec![1, 0x08, 0x20, 32, 3];
    want.extend([7; 31]);
    assert_eq!(link.sent(), [want], "the same bytes link::hci builds");
}

#[test]
fn events_and_acl_data_reach_the_host() {
    let link = MockLink::default();
    let t = HciTransport::new(&link);
    let mut rx = [0u8; 259];
    link.deliver(&[4, event::HARDWARE_ERROR, 1, 0x42]);
    let p: ControllerToHostPacket = ready(t.read(&mut rx)).unwrap();
    assert!(matches!(p, ControllerToHostPacket::Event(e) if e.data == [0x42]));

    let mut b = [0u8; 300];
    let n = hci::encode_acl(0x0ABC, 0b10, &[5; hci::ACL_MAX], &mut b).unwrap();
    link.deliver(&b[..n]);
    let p: ControllerToHostPacket = ready(t.read(&mut rx)).unwrap();
    assert!(matches!(p, ControllerToHostPacket::Acl(a) if a.handle().raw() == 0x0ABC && a.data() == [5; hci::ACL_MAX]));
}

#[test]
fn what_the_controller_may_not_send_is_an_error_and_the_next_packet_still_arrives() {
    let link = MockLink::default();
    let t = HciTransport::new(&link);
    let mut rx = [0u8; 259];
    for (bad, want) in [
        (&[][..], Error::Packet(HciError::Empty)),
        (&[1, 3, 0x0C, 0], Error::Direction),
        (&[3, 0, 0, 0], Error::Packet(HciError::BadIndicator)),
        (&[5, 0, 0, 0, 0], Error::Packet(HciError::BadIndicator)),
        (&[4, 0x0E, 4, 1], Error::Packet(HciError::BadLength)),
        (&[4, 0x10, 1, 0, 0], Error::Packet(HciError::BadLength)),
        (&[4; 260], Error::Pipe(PipeError::Oversize)),
    ] {
        link.deliver(bad);
        let got: Result<ControllerToHostPacket, _> = ready(t.read(&mut rx));
        assert_eq!(got.err(), Some(want), "{bad:?}");
    }
    link.deliver(&[4, event::HARDWARE_ERROR, 1, 1]);
    assert!(ready(t.read::<ControllerToHostPacket>(&mut rx)).is_ok());
}

#[test]
fn a_write_waits_for_credit_and_is_woken_by_it() {
    let link = MockLink::with_credits(0);
    let t = HciTransport::new(&link);
    let woken = Arc::new(Count(AtomicUsize::new(0)));
    let waker = Waker::from(woken.clone());
    let cmd = Reset::new();
    let mut w = pin!(t.write(&cmd));
    assert!(w.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());
    assert!(link.sent().is_empty());
    link.grant(1);
    assert_eq!(woken.0.load(Ordering::Relaxed), 1);
    assert_eq!(poll(w), Poll::Ready(Ok(())));
    assert_eq!(link.sent().len(), 1, "once, not again after the wait");
}

#[test]
fn a_dropped_read_or_write_loses_no_packet_and_sends_no_half_of_one() {
    let link = MockLink::with_credits(0);
    let t = HciTransport::new(&link);
    let mut rx = [0u8; 259];
    assert!(poll(pin!(t.read::<ControllerToHostPacket>(&mut rx))).is_pending());
    assert!(poll(pin!(t.write(&Reset::new()))).is_pending());
    link.deliver(&[4, event::HARDWARE_ERROR, 1, 7]);
    link.grant(1);
    assert!(link.sent().is_empty(), "the dropped command never goes out");
    let p: ControllerToHostPacket = ready(t.read(&mut rx)).unwrap();
    assert!(matches!(p, ControllerToHostPacket::Event(e) if e.data == [7]));
}

#[test]
fn a_host_packet_the_link_does_not_carry_is_refused_before_the_link() {
    let link = MockLink::with_credits(8);
    let t = HciTransport::new(&link);
    let acl =
        |data| AclPacket::new(ConnHandle::new(1), AclPacketBoundary::Complete, AclBroadcastFlag::PointToPoint, data);
    assert_eq!(ready(t.write(&acl(&[0; hci::ACL_MAX + 1]))), Err(Error::Packet(HciError::Oversize)));
    assert_eq!(ready(t.write(&acl(&[0; 600]))), Err(Error::Packet(HciError::Oversize)));
    assert!(link.sent().is_empty());
    assert_eq!(ready(t.write(&acl(&[0; hci::ACL_MAX]))), Ok(()));
    assert_eq!(link.sent()[0].len(), 5 + hci::ACL_MAX);
}

#[test]
fn without_bluetooth_on_the_c6_both_ways_say_so() {
    let link = MockLink::with_credits(8);
    link.0.borrow_mut().down = true;
    let t = HciTransport::new(&link);
    let mut rx = [0u8; 259];
    assert_eq!(ready(t.write(&Reset::new())), Err(Error::Pipe(PipeError::Down)));
    assert_eq!(ready(t.read::<ControllerToHostPacket>(&mut rx)).err(), Some(Error::Pipe(PipeError::Down)));
}

/// Reads one payload the way `ExternalController` does while `cmd` waits for its answer.
fn read_error(answer: &[u8]) -> Option<Error> {
    let link = MockLink::with_credits(8);
    let c = ExternalController::<_, 4>::new(HciTransport::new(&link));
    let cmd = ReadLocalVersionInformation::new();
    let mut run = pin!(ControllerCmdSync::exec(&c, &cmd));
    assert!(poll(run.as_mut()).is_pending());
    link.deliver(answer);
    let mut buf = c.alloc_buf().unwrap();
    let got = match poll(pin!(c.read(&mut buf))) {
        Poll::Ready(r) => r.err(),
        Poll::Pending => None,
    };
    let _ = poll(run.as_mut());
    got
}

#[test]
fn an_answer_of_another_size_is_an_error_not_a_panic() {
    const V: u16 = opcode::READ_LOCAL_VERSION;
    assert_eq!(read_error(&complete(V, &[0, 1, 2, 3, 4, 5, 6, 7, 8])), None);
    // bt-hci alone panics on these: its buffer for the answer is 8 bytes
    for n in [10, 41, 252] {
        assert_eq!(read_error(&complete(V, &vec![0; n])), Some(Error::Answer(V)), "{n} bytes");
        assert_eq!(read_error(&complete(V, &vec![1; n])), Some(Error::Answer(V)), "{n} bytes, refused");
    }
    for n in 0..9 {
        assert_eq!(read_error(&complete(V, &vec![0; n])), Some(Error::Answer(V)), "{n} bytes");
    }
    assert_eq!(read_error(&complete(V, &[0x0C])), None, "a refusal may be the status alone");
    assert_eq!(read_error(&complete(0x1234, &[0])), Some(Error::Answer(0x1234)), "nobody asked");
    assert_eq!(read_error(&complete(0, &[0])), Some(Error::Answer(0)), "opcode 0 has nothing to say");
    assert_eq!(read_error(&[4, event::COMMAND_COMPLETE, 2, 1, 0]), Some(Error::Content), "no whole opcode");
    assert_eq!(read_error(&[4, event::COMMAND_STATUS, 4, 0, 1, 1, 0x10]), Some(Error::Answer(V)), "still busy");
    assert_eq!(read_error(&[4, event::COMMAND_STATUS, 3, 1, 1, 1]), Some(Error::Content), "cut off");
    assert_eq!(read_error(&[4, event::COMMAND_STATUS, 4, 1, 1, 1, 0x10]), None, "refused");
}

#[test]
fn a_command_whose_answer_size_is_unknown_never_goes_out() {
    let link = MockLink::with_credits(8);
    let t = HciTransport::new(&link);
    let cmd = bt_hci::cmd::le::LeRand::new();
    assert_eq!(ready(t.write(&cmd)), Err(Error::Command(0x2018)));
    assert!(link.sent().is_empty());
}

#[test]
fn nonsense_never_panics() {
    // every cut and every single wrong byte of a good answer, then noise behind each indicator and event code
    let good = complete(opcode::READ_LOCAL_VERSION, &[0, 0x0C, 1, 0, 0x0C, 0xE5, 0x02, 9, 0]);
    for n in 0..good.len() {
        assert!(read_error(&good[..n]).is_some(), "cut at {n}");
        for v in 0..=255 {
            let mut bad = good.clone();
            bad[n] = v;
            read_error(&bad);
        }
    }
    let mut x = 0x2545_F491u32;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x as u8
    };
    for round in 0..20_000 {
        let n = usize::from(next());
        let mut p: Vec<u8> = (0..n).map(|_| next()).collect();
        // three of four with a right header, so that the noise gets past the framing
        if round % 4 != 0 && n >= 3 {
            p[0] = 4;
            p[1] = if round % 4 == 1 { event::COMMAND_COMPLETE } else { p[1] };
            p[2] = (n - 3) as u8;
        }
        read_error(&p);
    }
}

#[test]
fn a_reason_names_the_byte_that_matters() {
    assert_eq!(Error::Refused(bt_hci::param::Error::CMD_DISALLOWED).reason(), ("refused", 0x0C));
    assert_eq!(Error::Hardware(3).reason(), ("hardware error", 3));
    assert_eq!(Error::Answer(0x0C03).reason().1, 0x0C03);
    assert_eq!(Error::Timeout.reason(), ("timeout", 0));
}
