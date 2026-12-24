extern crate std;
use super::*;
use lichen_abi::msg::{decode as dec, encode, Header};
use lichen_abi::svc::netlink::{Reply, Request, CHUNK};
use std::boxed::Box;

struct H(u32);
impl Host for H {
    fn is_net(&self, pid: u32) -> bool {
        pid == self.0
    }
}

const NET: ConnInfo = ConnInfo { conn: 1, client: 1, pid: 7, badge: 0, caps: 0 };

type Svc = NetLinkSvc<H, 4, 2>;

fn svc() -> Svc {
    let mut s = Svc::new(H(7));
    s.set_link(true);
    s
}

/// One call; the reply is rendered to a string so the borrow ends.
fn call(s: &mut Svc, c: &ConnInfo, r: &Request<'_>) -> Result<std::string::String, isize> {
    let mut b = [0u8; MSG_MAX];
    let n = encode(r, 1, &mut b).unwrap();
    match s.call(id::NETLINK, c, &mut b, n, Moved::NONE, false) {
        SvcOut::Reply { len, .. } => Ok(std::format!("{:?}", dec::<Reply>(&b[..len as usize]).unwrap().1.unwrap())),
        SvcOut::Fail(e) => Err(e),
        SvcOut::Hold => panic!("held"),
    }
}

fn read_part(s: &mut Svc, offset: u16) -> Result<(u16, std::vec::Vec<u8>), isize> {
    let mut b = [0u8; MSG_MAX];
    let n = encode(&Request::RxRead { offset }, 1, &mut b).unwrap();
    match s.call(id::NETLINK, &NET, &mut b, n, Moved::NONE, false) {
        SvcOut::Reply { len, .. } => match dec::<Reply>(&b[..len as usize]).unwrap().1.unwrap() {
            Reply::Rx { total, data, .. } => Ok((total, data.to_vec())),
            r => panic!("{r:?}"),
        },
        SvcOut::Fail(e) => Err(e),
        SvcOut::Hold => panic!(),
    }
}

fn frame(n: usize, tag: u8) -> std::vec::Vec<u8> {
    (0..n).map(|i| tag.wrapping_add(i as u8)).collect()
}

fn send(s: &mut Svc, f: &[u8]) -> Result<(), isize> {
    for (i, part) in f.chunks(CHUNK).enumerate() {
        let r = Request::TxPart { total: f.len() as u16, offset: (i * CHUNK) as u16, data: part };
        call(s, &NET, &r)?;
    }
    Ok(())
}

#[test]
fn only_the_net_process_is_served() {
    let mut s = svc();
    let other = ConnInfo { pid: 8, ..NET };
    assert_eq!(call(&mut s, &other, &Request::Status), Err(err::EPERM));
    assert_eq!(call(&mut s, &other, &Request::RxPop), Err(err::EPERM));
    assert!(call(&mut s, &NET, &Request::Status).is_ok());
}

#[test]
fn a_full_frame_arrives_in_parts_in_order_and_pops() {
    let mut s = svc();
    let f = frame(1514, 3);
    assert!(s.deliver(&f));
    let mut got = std::vec::Vec::new();
    let mut parts = 0;
    loop {
        let (total, d) = read_part(&mut s, got.len() as u16).unwrap();
        assert_eq!(total, 1514);
        got.extend_from_slice(&d);
        parts += 1;
        if got.len() >= 1514 {
            break;
        }
    }
    assert_eq!((got, parts), (f, 8), "1514 bytes in 200-byte parts");
    assert_eq!(call(&mut s, &NET, &Request::RxPop), Ok("Popped".into()));
    assert_eq!(read_part(&mut s, 0), Err(err::EAGAIN), "empty queue");
    assert_eq!(call(&mut s, &NET, &Request::RxPop), Err(err::EAGAIN));
}

#[test]
fn receive_keeps_order_and_drops_the_newest_when_full() {
    let mut s = svc();
    for i in 0..4 {
        assert!(s.deliver(&frame(60, i)));
    }
    assert!(!s.deliver(&frame(60, 9)), "queue of 4 is full");
    for i in 0..4 {
        assert_eq!(read_part(&mut s, 0).unwrap().1, frame(60, i));
        call(&mut s, &NET, &Request::RxPop).unwrap();
    }
    let st = call(&mut s, &NET, &Request::Status).unwrap();
    assert!(st.contains("rx_dropped: 1") && st.contains("rx_queued: 0"), "{st}");
    assert!(!s.deliver(&[0; 13]) && !s.deliver(&[0; 1515]), "bad lengths never queue");
    assert_eq!(read_part(&mut s, 60), Err(err::EAGAIN));
}

#[test]
fn a_part_past_the_end_is_refused_and_the_frame_stays() {
    let mut s = svc();
    s.deliver(&frame(100, 1));
    assert_eq!(read_part(&mut s, 100), Err(err::EINVAL));
    assert_eq!(read_part(&mut s, 0).unwrap().0, 100);
}

#[test]
fn send_assembles_parts_and_queues_one_frame() {
    let mut s = svc();
    let f = frame(1000, 5);
    send(&mut s, &f).unwrap();
    assert_eq!(s.take_tx(), Some(&f[..]));
    s.tx_sent();
    assert_eq!(s.take_tx(), None);
}

#[test]
fn out_of_order_or_mixed_parts_abandon_the_frame() {
    let mut s = svc();
    let f = frame(500, 2);
    call(&mut s, &NET, &Request::TxPart { total: 500, offset: 0, data: &f[..200] }).unwrap();
    // a gap
    assert_eq!(call(&mut s, &NET, &Request::TxPart { total: 500, offset: 300, data: &f[300..500] }), Err(err::EINVAL));
    // the abandoned frame cannot be finished from where it stood
    assert_eq!(call(&mut s, &NET, &Request::TxPart { total: 500, offset: 200, data: &f[200..400] }), Err(err::EINVAL));
    // a fresh frame starts at offset 0 and goes through
    send(&mut s, &f).unwrap();
    assert_eq!(s.take_tx(), Some(&f[..]));
    // a different total mid-frame is a mix
    s.tx_sent();
    call(&mut s, &NET, &Request::TxPart { total: 500, offset: 0, data: &f[..200] }).unwrap();
    assert_eq!(call(&mut s, &NET, &Request::TxPart { total: 600, offset: 200, data: &f[200..400] }), Err(err::EINVAL));
}

#[test]
fn a_full_transmit_queue_drops_the_new_frame_and_says_eagain() {
    let mut s = svc();
    send(&mut s, &frame(60, 1)).unwrap();
    send(&mut s, &frame(60, 2)).unwrap();
    assert_eq!(send(&mut s, &frame(60, 3)), Err(err::EAGAIN));
    assert_eq!(s.take_tx(), Some(&frame(60, 1)[..]), "the queued frames are intact");
    s.tx_sent();
    assert_eq!(s.take_tx(), Some(&frame(60, 2)[..]));
    assert!(call(&mut s, &NET, &Request::Status).unwrap().contains("tx_dropped: 1"));
}

#[test]
fn link_loss_flushes_everything_and_changes_the_epoch() {
    let mut s = svc();
    s.deliver(&frame(60, 1));
    send(&mut s, &frame(60, 2)).unwrap();
    call(&mut s, &NET, &Request::TxPart { total: 500, offset: 0, data: &[0; 200] }).unwrap();
    let before = call(&mut s, &NET, &Request::Status).unwrap();
    s.set_link(false);
    assert_eq!(read_part(&mut s, 0), Err(err::EAGAIN));
    assert_eq!(s.take_tx(), None);
    assert_eq!(send(&mut s, &frame(60, 3)), Err(err::ENETDOWN));
    assert!(!s.deliver(&frame(60, 4)), "nothing is queued while down");
    let down = call(&mut s, &NET, &Request::Status).unwrap();
    s.set_link(true);
    let up = call(&mut s, &NET, &Request::Status).unwrap();
    assert!(
        before.contains("epoch: 1") && down.contains("epoch: 2") && up.contains("epoch: 3"),
        "{before} {down} {up}"
    );
    // the half-sent frame did not survive the loss
    assert_eq!(call(&mut s, &NET, &Request::TxPart { total: 500, offset: 200, data: &[0; 200] }), Err(err::EINVAL));
}

#[test]
fn protocol_errors_and_closing() {
    let mut s = svc();
    let mut b = [0u8; MSG_MAX];
    // oneway, a moved handle, garbage and a wrong version
    let n = encode(&Request::Status, 1, &mut b).unwrap();
    assert_eq!(s.call(id::NETLINK, &NET, &mut b, n, Moved::NONE, true), SvcOut::Fail(err::ENOTSUP));
    assert_eq!(s.call(id::NETLINK, &NET, &mut b, 3, Moved::NONE, false), SvcOut::Fail(err::EINVAL));
    let mut bad = b;
    bad[2] = 9;
    assert_eq!(s.call(id::NETLINK, &NET, &mut bad, n, Moved::NONE, false), SvcOut::Fail(err::ENOTSUP));
    assert!(Header::peek(&b[..n]).is_ok());
    // a connection that ends abandons a half-sent frame
    call(&mut s, &NET, &Request::TxPart { total: 500, offset: 0, data: &[0; 200] }).unwrap();
    s.closed(id::NETLINK, &NET);
    assert_eq!(call(&mut s, &NET, &Request::TxPart { total: 500, offset: 200, data: &[0; 200] }), Err(err::EINVAL));
    const { assert!(lichen_abi::manifest::SD_SERVICES & (1 << id::NETLINK) == 0, "no SD app can name the frame link") };
}

#[test]
fn the_station_mac_is_reported_and_survives_a_link_loss() {
    let mut s = svc();
    assert!(call(&mut s, &NET, &Request::Status).unwrap().contains("mac: [0, 0, 0, 0, 0, 0]"));
    s.set_link_mac(false, [2, 0, 0, 0, 0, 9]);
    s.set_link(true);
    assert!(call(&mut s, &NET, &Request::Status).unwrap().contains("mac: [2, 0, 0, 0, 0, 9]"));
}

struct Zst;
impl Host for Zst {
    fn is_net(&self, pid: u32) -> bool {
        pid == 7
    }
}

fn signals(s: &mut Svc) -> std::vec::Vec<u8> {
    let mut v = std::vec::Vec::new();
    s.poll(&mut |svc, e| match e {
        SvcEvent::Signal { conn } if svc == id::NETLINK => v.push(conn),
        e => panic!("{svc} {e:?}"),
    });
    v
}

/// #986: net-svc sleeps until it is signalled, so every piece of news is told, once, and nothing else is.
#[test]
fn news_is_signalled_once_and_only_while_the_connection_lives() {
    let mut s = svc();
    assert!(signals(&mut s).is_empty(), "nobody has called yet");
    call(&mut s, &NET, &Request::Status).unwrap();
    assert_eq!(signals(&mut s), [NET.conn], "the link came up before the first call");
    assert!(signals(&mut s).is_empty(), "told once");
    // frames: a burst is one signal, a frame the service did not take is none
    assert!(s.deliver(&frame(60, 1)) && s.deliver(&frame(60, 2)));
    assert_eq!(signals(&mut s), [NET.conn]);
    assert!(signals(&mut s).is_empty());
    assert!(!s.deliver(&[0; 13]));
    s.set_link(true);
    send(&mut s, &frame(60, 3)).unwrap();
    assert!(signals(&mut s).is_empty(), "no frame came and the link is as it was");
    // the link and the station's address
    s.set_link(false);
    assert_eq!(signals(&mut s), [NET.conn]);
    s.set_link_mac(false, [2, 0, 0, 0, 0, 9]);
    assert_eq!(signals(&mut s), [NET.conn]);
    s.set_link_mac(true, [2, 0, 0, 0, 0, 9]);
    assert_eq!(signals(&mut s), [NET.conn]);
    // a stranger's call is refused and does not take the signal over
    let other = ConnInfo { conn: 5, pid: 8, ..NET };
    assert_eq!(call(&mut s, &other, &Request::Status), Err(err::EPERM));
    s.deliver(&frame(60, 4));
    assert_eq!(signals(&mut s), [NET.conn]);
    // another connection's end is not this one's; its own end is, also when the process is no longer the net process
    s.closed(id::NETLINK, &other);
    s.deliver(&frame(60, 5));
    assert_eq!(signals(&mut s), [NET.conn]);
    s.host().0 = 0;
    s.closed(id::NETLINK, &NET);
    s.deliver(&frame(60, 6));
    s.set_link(false);
    assert!(signals(&mut s).is_empty(), "the connection has ended");
    // the next life hears of what waits after its first call
    s.host().0 = 9;
    let next = ConnInfo { conn: 3, pid: 9, ..NET };
    call(&mut s, &next, &Request::Status).unwrap();
    assert_eq!(signals(&mut s), [3]);
}

/// #986: the windows of four connections (8 KB each, in frames of 1,460 bytes of payload) arrive before net-svc had its turn, and
/// two connections send theirs: nothing is dropped, and it all still fits the block.
#[test]
fn the_kernels_queues_hold_the_windows_of_several_connections() {
    let mut s: Box<NetLinkSvc<Zst, RX_FRAMES, TX_FRAMES>> = Box::new(NetLinkSvc::new(Zst));
    s.set_link(true);
    let (window, sends) = (12_288usize.div_ceil(1460), 8192usize.div_ceil(1460));
    for i in 0..3 * window {
        assert!(s.deliver(&frame(1514, i as u8)), "frame {i} was dropped");
    }
    let mut b = [0u8; MSG_MAX];
    for i in 0..2 * sends {
        for (k, part) in frame(1514, i as u8).chunks(CHUNK).enumerate() {
            let r = Request::TxPart { total: 1514, offset: (k * CHUNK) as u16, data: part };
            let n = encode(&r, 1, &mut b).unwrap();
            let out = s.call(id::NETLINK, &NET, &mut b, n, Moved::NONE, false);
            assert!(matches!(out, SvcOut::Reply { .. }), "frame {i}: {out:?}");
        }
    }
    assert_eq!(s.dropped(), (0, 0));
    assert!(core::mem::size_of::<NetLinkSvc<Zst, RX_FRAMES, TX_FRAMES>>() <= BLOCK);
}

/// The kernel takes the service's memory as a zeroed PSRAM block and uses it as it is: an all-zero value must be a fresh one.
#[test]
fn an_all_zero_service_is_a_fresh_one() {
    type Z = NetLinkSvc<Zst, RX_FRAMES, TX_FRAMES>;
    let mut zeroed: Box<Z> = unsafe { Box::new(core::mem::MaybeUninit::<Z>::zeroed().assume_init()) };
    let mut fresh: Box<Z> = Box::new(Z::new(Zst));
    for s in [&mut zeroed, &mut fresh] {
        s.set_link_mac(true, [2, 0, 0, 0, 0, 3]);
        assert!(s.deliver(&frame(60, 1)));
        assert_eq!(s.take_tx(), None);
    }
    let mut b = [0u8; MSG_MAX];
    let n = encode(&Request::Status, 1, &mut b).unwrap();
    let mut out = [[0u8; MSG_MAX]; 2];
    let mut lens = [0; 2];
    for (i, s) in [&mut zeroed, &mut fresh].into_iter().enumerate() {
        out[i][..n].copy_from_slice(&b[..n]);
        if let SvcOut::Reply { len, .. } = s.call(id::NETLINK, &NET, &mut out[i], n, Moved::NONE, false) {
            lens[i] = len as usize;
        }
    }
    assert!(lens[0] > 0 && lens[0] == lens[1] && out[0][..lens[0]] == out[1][..lens[1]], "same answers from both");
}
