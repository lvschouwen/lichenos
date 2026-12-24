//! Waiting for sockets (#766), against a mock kernel that plays the service's signals.
use super::*;
use crate::abi::err;
use crate::abi::msg;
use crate::abi::svc::input;
use crate::abi::svc::net::{Dad, ADDRS_MAX};
use crate::client::testutil::{error, reply};
use crate::client::RETRY_US;
use crate::events::Hub;
use crate::input::Input;
use crate::mock::MockOs;
use core::net::Ipv4Addr;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::vec::Vec;

/// What the service holds: the unread bytes of each open socket, whether the network is there, and how many reads that
/// find nothing are followed by data at once (what a wait then ends with).
#[derive(Default)]
struct Service {
    unread: BTreeMap<u32, Vec<u8>>,
    online: bool,
    /// The service has no stack yet: every request is ENETDOWN.
    down: bool,
    data_after: Option<u32>,
    asked: u32,
}

type Shared = Rc<RefCell<Service>>;

fn serve(os: &MockOs) -> Shared {
    let s = Shared::default();
    s.borrow_mut().online = true;
    let state = s.clone();
    os.serve(id::NET, move |os, bytes| {
        let (h, req) = msg::decode::<Request>(bytes).unwrap();
        let mut s = state.borrow_mut();
        s.asked += 1;
        if s.down {
            return error(&h, err::ENETDOWN);
        }
        match req.unwrap() {
            Request::Info => reply(&h, &Reply::Info { link_up: s.online, has_v4: s.online, has_v6: false }, None),
            Request::Addrs => {
                let a = AddrInfo {
                    link_up: s.online,
                    dad: Dad::Off,
                    ipv4: s.online.then_some((Ipv4Addr::new(192, 0, 2, 9), 24)),
                    gateway4: None,
                    link_local: None,
                    global6: None,
                    dns: [None; ADDRS_MAX],
                };
                reply(&h, &Reply::Addrs(a), None)
            }
            Request::Connect { .. } if !s.online => error(&h, err::ENETUNREACH),
            Request::Open { .. } => {
                let n = s.unread.len() as u32 + 1;
                s.unread.insert(n, Vec::new());
                reply(&h, &Reply::Sock(n), None)
            }
            Request::Recv { sock, .. } => {
                let Some(data) = s.unread.get_mut(&sock) else { return error(&h, err::EBADF) };
                if !data.is_empty() {
                    return reply(&h, &Reply::Data(&std::mem::take(data)), None);
                }
                match s.data_after {
                    Some(0) => drop(s.unread.insert(sock, b"late".to_vec())),
                    None => return error(&h, err::EAGAIN),
                    _ => {}
                }
                s.data_after = s.data_after.and_then(|n| n.checked_sub(1));
                os.signal_service(id::NET);
                error(&h, err::EAGAIN)
            }
            Request::Release { sock } => {
                s.unread.remove(&sock);
                reply(&h, &Reply::Released, None)
            }
            Request::DnsStart { .. } => reply(&h, &Reply::DnsStarted(1), None),
            Request::DnsPoll { id: 2.. } => error(&h, err::EBADF),
            Request::DnsPoll { .. } => {
                os.signal_service(id::NET);
                match s.data_after.take() {
                    Some(_) => reply(&h, &Reply::DnsPending, None),
                    None => reply(&h, &Reply::DnsDone([Some(IpAddr::from([192, 0, 2, 1])), None, None, None]), None),
                }
            }
            Request::DnsCancel { .. } => reply(&h, &Reply::DnsCancelled, None),
            _ => error(&h, err::ENOSYS),
        }
    });
    s
}

/// Data for a socket, and the signal the service gives with it.
fn arrive(os: &MockOs, s: &Shared, sock: Socket, data: &[u8]) {
    s.borrow_mut().unread.get_mut(&sock.0).unwrap().extend_from_slice(data);
    os.signal_service(id::NET);
}

fn keys(os: &MockOs) {
    os.serve(id::INPUT, |_, b| reply(&msg::decode::<input::Request>(b).unwrap().0, &input::Reply::Next(None), None));
}

const SECOND: Duration = Duration::from_secs(1);

fn read(n: &mut Net<&MockOs>, s: Socket) -> Result<Vec<u8>> {
    let mut b = [0; 16];
    n.recv(s, &mut b).map(|k| b[..k].to_vec())
}

#[test]
fn one_wait_serves_two_sockets_keys_and_a_timer() {
    let os = MockOs::new();
    let s = serve(&os);
    keys(&os);
    let mut hub = Hub::new(&os).unwrap();
    let mut net = Net::connect_with(&os, &mut hub).unwrap();
    let mut input = Input::connect(&os, &mut hub).unwrap();
    let (timer, tick) = hub.timer().unwrap();
    let (a, b) = (net.tcp(Family::Any).unwrap(), net.udp(Family::Any).unwrap());
    assert!(net.signals());
    os.advance(10_000_000);
    assert_eq!(hub.wait(0), Ok(0), "with two sockets open and nothing to read the app is not woken");

    arrive(&os, &s, b, b"for b");
    let bits = hub.wait_forever().unwrap();
    assert!(net.ready(bits) && !input.ready(bits) && !fired(bits, tick), "the network alone");
    assert_eq!((read(&mut net, a), read(&mut net, b)), (Err(Error::AGAIN), Ok(b"for b".to_vec())));
    assert_eq!(read(&mut net, b), Err(Error::AGAIN));
    assert_eq!(hub.wait(0), Ok(0));

    arrive(&os, &s, a, b"1");
    arrive(&os, &s, b, b"2");
    os.signal_service(id::INPUT);
    timer.set(0, 0).unwrap();
    os.advance(1);
    let bits = hub.wait_forever().unwrap();
    assert!(net.ready(bits) && input.ready(bits) && fired(bits, tick), "all of them end one wait");
    assert_eq!((read(&mut net, a), read(&mut net, b)), (Ok(b"1".to_vec()), Ok(b"2".to_vec())));
    assert_eq!(input.drain(|_| {}), Ok(0));
}

#[test]
fn waiting_for_one_socket_keeps_what_the_others_signal() {
    let os = MockOs::new();
    let s = serve(&os);
    keys(&os);
    let mut hub = Hub::new(&os).unwrap();
    let mut net = Net::connect_with(&os, &mut hub).unwrap();
    let input = Input::connect(&os, &mut hub).unwrap();
    let a = net.tcp(Family::Any).unwrap();
    s.borrow_mut().data_after = Some(3);
    os.signal_service(id::INPUT);
    let asked = s.borrow().asked;
    let mut b = [0; 16];
    assert_eq!(net.wait_on(&hub, SECOND, |n| n.recv(a, &mut b).map(Some)), Ok(4));
    assert_eq!(s.borrow().asked - asked, 5, "asked once and after each of four signals");
    let bits = hub.wait(0).unwrap();
    assert!(input.ready(bits), "the key pressed meanwhile is still there");
    assert!(net.ready(bits), "and so is what the other sockets may have");
    assert_eq!(hub.wait(0), Ok(0), "once");
}

#[test]
fn a_wait_that_nothing_ends_times_out_and_one_that_ends_at_once_wakes_nobody() {
    let os = MockOs::new();
    let s = serve(&os);
    let mut hub = Hub::new(&os).unwrap();
    let mut net = Net::connect_with(&os, &mut hub).unwrap();
    let a = net.tcp(Family::Any).unwrap();
    assert_eq!(net.wait_on(&hub, SECOND, |n| read(n, a).map(Some)), Err(Error::TIMEDOUT));
    s.borrow_mut().unread.insert(a.0, b"here".to_vec());
    assert_eq!(net.wait_on(&hub, SECOND, |n| read(n, a).map(Some)), Ok(b"here".to_vec()));
    assert_eq!(hub.wait(0), Ok(0));
    assert_eq!(net.wait_on::<()>(&hub, SECOND, |_| Err(Error::CONNRESET)), Err(Error::CONNRESET));
    let mut plain = Net::connect(&os).unwrap();
    assert!(!plain.signals() && !plain.ready(!0) && plain.bit().is_none());
    assert_eq!(plain.wait_on(&hub, SECOND, |_| Ok(Some(()))), Err(Error::INVAL));
}

#[test]
fn a_lookup_waits_on_the_signal() {
    let os = MockOs::new();
    let s = serve(&os);
    s.borrow_mut().data_after = Some(0);
    let mut hub = Hub::new(&os).unwrap();
    let mut net = Net::connect_with(&os, &mut hub).unwrap();
    let a = net.lookup_on(&hub, "name.test", Family::V4, SECOND).unwrap();
    assert_eq!(a.first(), Some(IpAddr::from([192, 0, 2, 1])));
    let asked = s.borrow().asked;
    assert!(net.lookup_on(&hub, "192.0.2.7", Family::V4, SECOND).is_ok());
    assert_eq!(s.borrow().asked, asked, "a literal asks nobody");
}

/// The service ends while an app waits for a socket: the wait ends with an error, each refused try is followed by another a
/// second later, and with the new service the app opens its socket again and is told as before.
#[test]
fn a_restarted_service_ends_the_wait_and_is_found_again() {
    let os = MockOs::new();
    serve(&os);
    let mut hub = Hub::new(&os).unwrap();
    let mut net = Net::connect_with(&os, &mut hub).unwrap();
    let a = net.tcp(Family::Any).unwrap();
    os.unserve(id::NET);
    assert!(net.wait_on(&hub, SECOND, |n| read(n, a).map(Some)).is_err());
    assert!(!net.is_connected());
    assert!(net.ready(hub.wait_forever().unwrap()), "call again");
    for _ in 0..3 {
        assert_eq!(net.tcp(Family::Any), Err(Error::NOENT));
        os.advance(RETRY_US - 1);
        assert_eq!(hub.wait(0), Ok(0), "no spinning");
        os.advance(1);
        assert!(net.ready(hub.wait_forever().unwrap()), "time to try again");
    }
    let s = serve(&os);
    let a = net.tcp(Family::Any).unwrap();
    assert!(net.is_connected());
    assert_eq!(hub.wait(0), Ok(0));
    arrive(&os, &s, a, b"new");
    assert!(net.ready(hub.wait_forever().unwrap()));
    assert_eq!(read(&mut net, a), Ok(b"new".to_vec()));
}

#[test]
fn a_read_that_did_not_get_through_ends_the_next_wait() {
    let os = MockOs::new();
    let s = serve(&os);
    let mut hub = Hub::new(&os).unwrap();
    let mut net = Net::connect_with(&os, &mut hub).unwrap();
    let a = net.tcp(Family::Any).unwrap();
    arrive(&os, &s, a, b"x");
    assert!(net.ready(hub.wait_forever().unwrap()));
    os.fail_next_ipc(Error::AGAIN);
    assert_eq!(read(&mut net, a), Err(Error::AGAIN));
    assert!(net.ready(hub.wait_forever().unwrap()), "that was not the service's EAGAIN");
    assert_eq!(read(&mut net, a), Ok(b"x".to_vec()));
}

/// The same loop on a kernel that cannot signal: the bit comes from a timer, and only while there is something to look at.
#[test]
fn without_the_signal_the_connections_own_timer_raises_the_bit() {
    let os = MockOs::base_only();
    let s = serve(&os);
    let mut hub = Hub::new(&os).unwrap();
    let mut net = Net::connect_with(&os, &mut hub).unwrap();
    let quiet = |net: &mut Net<&MockOs>, want: bool, why| {
        hub.wait(0).unwrap();
        os.advance(u64::from(PACE_US));
        assert_eq!(net.ready(hub.wait(0).unwrap()), !want, "{why}");
    };
    assert!(!net.signals());
    quiet(&mut net, true, "nothing is open");
    let (a, b) = (net.tcp(Family::Any).unwrap(), net.udp(Family::Any).unwrap());
    quiet(&mut net, false, "two sockets");
    quiet(&mut net, false, "again and again");
    net.release(a).unwrap();
    quiet(&mut net, false, "one socket");
    net.release(b).unwrap();
    quiet(&mut net, true, "none");
    assert_eq!(net.release(b), Ok(()));

    let l = net.dns_start("name.test", Family::V4).unwrap();
    quiet(&mut net, false, "a lookup");
    assert!(net.dns_poll(l).unwrap().is_some());
    quiet(&mut net, true, "that has ended");

    s.borrow_mut().online = false;
    net.info().unwrap();
    quiet(&mut net, false, "waiting for the network");
    s.borrow_mut().online = true;
    net.info().unwrap();
    quiet(&mut net, true, "it is there");

    let _ = net.tcp(Family::Any).unwrap();
    os.fail_next_ipc(Error::TIMEDOUT);
    assert!(net.info().is_err() && !net.is_connected());
    net.info().unwrap();
    quiet(&mut net, true, "the socket went with the connection");
}

#[test]
fn a_refused_connection_gives_its_bit_back() {
    for os in [MockOs::new(), MockOs::base_only()] {
        let mut hub = Hub::new(&os).unwrap();
        let open = os.open_count();
        assert!(Net::connect_with(&os, &mut hub).is_err());
        assert_eq!(os.open_count(), open);
        serve(&os);
        assert_eq!(Net::connect_with(&os, &mut hub).unwrap().bit(), Some(0));
    }
}

/// On such a kernel nobody tells either that the network came, so whoever was refused keeps looking until it is there.
#[test]
fn without_the_signal_a_refusal_for_want_of_a_network_keeps_the_timer_running() {
    let os = MockOs::base_only();
    let s = serve(&os);
    let mut hub = Hub::new(&os).unwrap();
    let mut net = Net::connect_with(&os, &mut hub).unwrap();
    let wakes = |net: &Net<&MockOs>| {
        hub.wait(0).unwrap();
        os.advance(u64::from(PACE_US));
        net.ready(hub.wait(0).unwrap())
    };
    s.borrow_mut().down = true;
    assert_eq!(net.addrs().map(|_| ()), Err(Error::NETDOWN));
    assert!(wakes(&net));
    s.borrow_mut().down = false;
    net.info().unwrap();
    assert!(!wakes(&net));
    s.borrow_mut().down = true;
    assert_eq!(net.tcp(Family::Any), Err(Error::NETDOWN));
    assert!(wakes(&net));
    s.borrow_mut().down = false;
    let a = net.tcp(Family::Any).unwrap();
    assert!(wakes(&net), "for the socket");
    // a lookup that is not there was not counted
    assert_eq!(net.dns_poll(Lookup(2)), Err(Error::BADF));
    assert!(wakes(&net));
    net.release(a).unwrap();
    assert!(!wakes(&net), "the network is there and nothing is open");

    // a socket opens without a network; that it finds no way is what is left to wait for after its release
    s.borrow_mut().online = false;
    net.info().unwrap();
    let a = net.tcp(Family::Any).unwrap();
    assert_eq!(net.connect_addr(a, IpAddr::from([192, 0, 2, 1]), 7), Err(Error::NETUNREACH));
    net.release(a).unwrap();
    assert!(wakes(&net));
    net.addrs().unwrap();
    assert!(wakes(&net), "still none");
    s.borrow_mut().online = true;
    net.addrs().unwrap();
    assert!(!wakes(&net), "the addresses show it as well as `info`");
}

#[test]
fn a_long_wait_lasts_until_its_deadline() {
    let os = MockOs::new();
    serve(&os);
    os.waits_take_time();
    let mut hub = Hub::new(&os).unwrap();
    let mut net = Net::connect_with(&os, &mut hub).unwrap();
    let a = net.tcp(Family::Any).unwrap();
    let hours = Duration::from_secs(3 * 3600);
    let start = Clock(&os).now().unwrap().as_micros();
    assert_eq!(net.wait_on(&hub, hours, |n| read(n, a).map(Some)), Err(Error::TIMEDOUT));
    assert_eq!(Clock(&os).now().unwrap().as_micros() - start, micros(hours));
}
