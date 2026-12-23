//! Size probe, not a program: drives every public entry point of the crate through an opaque link so the linker
//! keeps what the service would. Build with
//! `cargo build -p lichen-net --features size-probe --bin net-size-probe --target riscv32imac-unknown-none-elf --release`
//! and read `.text` with `llvm-size`; the service adds only wiring on top.
#![no_std]
#![no_main]

use core::hint::black_box;
use core::net::{IpAddr, Ipv4Addr};

use lichen_net::*;

struct Opaque;

impl Link for Opaque {
    fn up(&self) -> bool {
        black_box(true)
    }
    fn mtu(&self) -> usize {
        1514
    }
    fn recv(&mut self, buf: &mut [u8]) -> Option<usize> {
        let n = black_box(0usize);
        buf.get(..n).map(|b| b.len())
    }
    fn send(&mut self, frame: &[u8]) -> bool {
        black_box(frame.len()) > 0
    }
}

static mut ARENA: [u8; Class::STANDARD.arena_bytes()] = [0; Class::STANDARD.arena_bytes()];
static mut AUX: Aux = Aux::new();
static mut SLOTS: Slots<'static> = empty_slots();

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    // SAFETY: single-threaded probe, each static is borrowed once.
    let (arena, aux, slots) = unsafe {
        (&mut *core::ptr::addr_of_mut!(ARENA), &mut *core::ptr::addr_of_mut!(AUX), &mut *core::ptr::addr_of_mut!(SLOTS))
    };
    let mut cfg = Config::new(black_box([2, 0, 0, 0, 0, 2]), black_box(1));
    cfg.ipv4 = V4Mode::Dhcp;
    let Ok(mut net) = NetStack::new(Opaque, cfg, Class::STANDARD, arena, aux, &mut slots[..]) else { loop {} };
    let mut server = Server::new(Quota { sockets: 4, bytes: 32768, dns: 2 });
    let o = OwnerId(0);
    let _ = net.register_owner(o, Caps::ALL, Quota { sockets: 4, bytes: 32768, dns: 2 });
    let mut t = 0u64;
    loop {
        t = t.wrapping_add(black_box(5));
        net.poll(t);
        server.signal(&mut net, |b| black_box(b) as isize);
        let _ = net.next_wakeup();
        let _ = net.status();
        let ip = IpAddr::V4(Ipv4Addr::from(black_box(0x0a000001u32)));
        let mut buf = [0u8; 64];
        if let Ok(s) = net.tcp_open(o, Family::Any) {
            let _ = net.tcp_connect(o, s, ip, 7);
            let _ = net.tcp_connect_host(o, s, "host.example", 7);
            let _ = net.tcp_listen(o, s, 8080);
            let _ = net.tcp_send(o, s, &buf);
            let _ = net.tcp_recv(o, s, &mut buf);
            let _ = net.tcp_status(o, s);
            let _ = net.tcp_close(o, s);
            let _ = net.tcp_cancel(o, s);
            let _ = net.tcp_release(o, s);
        }
        if let Ok(u) = net.udp_open(o, Family::V6) {
            let _ = net.udp_bind(o, u, 9);
            let _ = net.udp_send_to(o, u, ip, 7, &buf);
            let _ = net.udp_recv_from(o, u, &mut buf);
            let _ = net.udp_release(o, u);
        }
        if let Ok(d) = net.dns_query(o, "host.example", Family::Any) {
            let _ = net.dns_poll(o, d);
            let _ = net.dns_cancel(o, d);
        }
        let mut reply = [0u8; 256];
        let req = [0u8; 64];
        let _ = server.serve(&mut net, black_box(1), black_box(1), black_box(0x40), &req[..black_box(16)], &mut reply);
        if black_box(false) {
            server.closed(&mut net, 1, 1);
            net.release_owner(o);
        }
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}
