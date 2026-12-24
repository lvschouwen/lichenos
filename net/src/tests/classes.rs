use super::*;

#[test]
fn class_arithmetic_is_what_the_service_asks_its_manifest_for() {
    // 2 directions x (tcp x buf + udp x buf)
    assert_eq!(Class::SMALL.arena_bytes(), 2 * (4 * 2048 + 2 * 1536));
    assert_eq!(Class::STANDARD.arena_bytes(), 8 * (12_288 + 8192) + 2 * 4 * 1536);
    assert_eq!(Class::LARGE.arena_bytes(), 2 * (16 * 8192 + 8 * 1536));
    assert_eq!(Class::STANDARD.socket_slots(), 8 + 4 + 2);
    assert!([Class::SMALL, Class::STANDARD, Class::LARGE].iter().all(Class::valid));
    // the manifest grant a service of each class asks for, and the heap block (power of two, 64 KiB minimum) it gets
    for (c, block) in [(Class::SMALL, 128 << 10), (Class::STANDARD, 256 << 10), (Class::LARGE, 512 << 10)] {
        let grant = c.heap_grant(SERVICE_OVERHEAD) as u32;
        assert_eq!(lichen_abi_service_block(grant), block, "{c:?} grant {grant}");
    }
    assert!(!Class { tcp: 0, ..Class::SMALL }.valid());
    assert!(!Class { tcp: MAX_TCP + 1, ..Class::SMALL }.valid());
}

fn lichen_abi_service_block(grant: u32) -> u32 {
    grant.next_power_of_two().max(64 << 10)
}

#[test]
fn a_small_class_holds_exactly_its_sockets() {
    let mut l = lab_class(PeerCfg { dns: names(), ..PeerCfg::default() }, V4Mode::Dhcp, true, Class::SMALL);
    l.online();
    l.net.release_owner(APP);
    l.net.register_owner(APP, Caps::ALL, Quota { sockets: 200, bytes: 1 << 30, dns: 2 }).unwrap();
    let o = APP;
    let tcp: std::vec::Vec<_> = (0..4).map(|_| l.net.tcp_open(o, Family::Any).unwrap()).collect();
    assert_eq!(l.net.tcp_open(o, Family::Any), Err(Error::NoSlot), "5th tcp socket of a 4-socket class");
    // of the two UDP sockets the last is the time sync's (#968)
    let u = l.net.udp_open(o, Family::Any).unwrap();
    assert_eq!(l.net.udp_open(o, Family::Any), Err(Error::Quota));
    TimeSync::register(&mut l.net).unwrap();
    l.net.udp_open(SERVICE_OWNER, Family::Any).unwrap();
    assert_eq!(l.net.udp_open(SERVICE_OWNER, Family::Any), Err(Error::NoSlot));
    // all of them are usable, not just allocated
    for t in &tcp {
        assert_eq!(l.net.tcp_status(o, *t).unwrap().phase, TcpPhase::Idle);
    }
    let s = tcp[3];
    l.net.tcp_connect(o, s, IpAddr::V4(REMOTE4), 7).unwrap();
    l.established(s);
    l.echo_tcp_as(o, s);
    l.net.udp_send_to(o, u, IpAddr::V4(ROUTER4), 7, b"ping").unwrap();
    assert!(l.until(2000, |l| l.net.udp_recv_from(o, u, &mut [0u8; 8]).is_ok()));
    assert_eq!(l.net.owner_usage(o).map(|x| x.1), Some((4 * 2 * 2048 + 2 * 1536) as u32));
}

#[test]
fn a_too_small_arena_or_slot_array_is_refused_not_truncated() {
    let mk = |arena: usize, slots: usize| {
        let wire = new_wire();
        let a: &'static mut [u8] = Box::leak(std::vec![0u8; arena].into_boxed_slice());
        let aux: &'static mut Aux = Box::leak(Box::new(Aux::new()));
        let sl: &'static mut Slots<'static> = Box::leak(Box::new(empty_slots()));
        let cfg = Config::new(HOST_MAC, 1);
        NetStack::new(HostLink(wire), cfg, Class::STANDARD, a, aux, &mut sl[..slots]).map(|_| ())
    };
    let need = Class::STANDARD.arena_bytes();
    assert_eq!(mk(need, Class::STANDARD.socket_slots()), Ok(()));
    assert_eq!(mk(need - 1, Class::STANDARD.socket_slots()), Err(Error::NoSlot));
    assert_eq!(mk(need, Class::STANDARD.socket_slots() - 1), Err(Error::NoSlot));
}

#[test]
fn what_the_state_costs() {
    // Printed for the commit message; the asserts only pin the order of magnitude so a growth shows up in review.
    let (slot, aux) = (core::mem::size_of::<smoltcp::iface::SocketStorage<'static>>(), core::mem::size_of::<Aux>());
    let st = core::mem::size_of::<NetStack<'static, HostLink>>();
    std::println!(
        "size_of: SocketStorage {slot} B x {} slots = {} B, Aux {aux} B, NetStack {st} B",
        MAX_SLOTS,
        slot * MAX_SLOTS
    );
    assert!(slot < 1024 && aux < 8192 && st < 16384, "{slot} {aux} {st}");
}
