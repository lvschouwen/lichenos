//! The host session against the C6's own engine (`lichen-c6-sdio`), in memory: a simulated slave arms the engine's
//! receive buffers, counts tokens and packet bytes as the registers do, shows register 0 and the boot generation, and
//! services slave interrupt 0 like the C6's sdio thread. The host side is the real `Session`.
use crate::session::*;
use crate::{Wire, BL_GET, BL_REPLY, BL_SET, DIAG_ECHO, DIAG_ECHO_REPLY, DIAG_LINE};
use lichen_c6_sdio::engine::{
    Backlight, Bufs, Engine, Time, DIAG_ECHO as D_ECHO, DIAG_ECHO_REPLY as D_REPLY, DIAG_LINE as D_LINE,
};
use std::boxed::Box;
use std::collections::VecDeque;
use std::vec::Vec;

mod reconnect;

#[derive(Default)]
struct Bl {
    lvl: (u8, u8),
}
impl Backlight for Bl {
    fn apply(&mut self, d: u8, k: u8) -> Option<(u8, u8)> {
        let rb = |p: u8| lichen_c6_sdio::backlight::percent(lichen_c6_sdio::backlight::duty(p));
        self.lvl = (rb(d), rb(k));
        Some(self.lvl)
    }
    fn level(&self) -> (u8, u8) {
        self.lvl
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BusErr;

struct Slave {
    eng: Engine<Bl>,
    bufs: Box<Bufs>,
    armed: VecDeque<u8>,
    now: u32,
    reg0: u8,
    boot_gen: u32,
    /// The slave answers (IO ready, registers, DMA) from this time on: a C6 that is still booting does not.
    ready_at: u32,
    intr_pending: bool,
    /// Interrupts to lose (as the C6 does while it boots).
    drop_intr: u32,
    /// The device thread does not run (a hung C6): the bus still answers.
    frozen: bool,
    /// Bus operations to fail.
    fail_ops: u32,
    inflight: Option<(u8, u16)>,
    last_pkt: u32,
    /// Host frames that crossed (valid or not), for the books.
    host_frames: u32,
    gen_counter: u32,
    /// The C6 handles each frame the moment it lands (as the hardware's DMA and ISR do): its ring never runs dry.
    inline_service: bool,
    /// The device image predates minor 3 (the `c6rec` of #899): a HELLO longer than the minor-2 form is not understood
    /// and gets no answer, which the model makes by letting the frame arrive damaged.
    legacy: bool,
    /// Host frames to damage on their way into the buffer.
    lose_frames: u32,
    /// The same for frames to the host.
    lose_reads: u32,
}

impl Slave {
    fn new() -> Slave {
        Slave {
            eng: Engine::new(0xAABB_CCDD, [7; 16], 42, Bl::default()).with_station().with_lora(),
            bufs: Box::new(Bufs::new()),
            armed: VecDeque::new(),
            now: 1000,
            reg0: 0,
            boot_gen: 42,
            ready_at: 0,
            intr_pending: false,
            drop_intr: 0,
            frozen: false,
            fail_ops: 0,
            inflight: None,
            last_pkt: 0,
            host_frames: 0,
            gen_counter: 42,
            inline_service: false,
            legacy: false,
            lose_frames: 0,
            lose_reads: 0,
        }
    }

    fn alive(&self) -> bool {
        self.now >= self.ready_at
    }

    /// The C6 resets: a new engine, a new boot generation, register 0 back at 0, and no answer for `boot_ms`.
    fn reset_c6(&mut self, boot_ms: u32) {
        self.gen_counter += 1;
        self.boot_gen = self.gen_counter;
        self.eng = Engine::new(0xAABB_CCDD, [7; 16], self.boot_gen, Bl::default()).with_station().with_lora();
        *self.bufs = Bufs::new();
        self.armed.clear();
        self.inflight = None;
        self.last_pkt = 0;
        self.reg0 = 0;
        self.intr_pending = false;
        self.ready_at = self.now + boot_ms;
    }

    fn arm(&mut self) {
        while let Some(b) = self.eng.rx_arm() {
            self.armed.push_back(b);
        }
    }

    /// One wake of the C6's sdio thread.
    fn service(&mut self) {
        if !self.alive() || self.frozen {
            return;
        }
        if self.intr_pending {
            self.intr_pending = false;
            self.eng.resync();
            self.armed.clear();
            self.inflight = None;
            self.last_pkt = 0;
            self.reg0 = self.reg0.wrapping_add(1);
        }
        for _ in 0..4 {
            self.arm();
            let t = Time { ms: self.now, us: u64::from(self.now) * 1000 };
            self.eng.poll(&mut self.bufs, t, self.now.wrapping_mul(2654435761));
            self.arm();
            if self.inflight.is_none()
                && let Some(s) = self.eng.tx_next()
            {
                self.inflight = Some((s.buf, s.len));
                self.last_pkt = s.pkt_len;
            }
        }
    }

    fn bus(&mut self) -> Result<(), BusErr> {
        if !self.alive() {
            return Err(BusErr);
        }
        if self.fail_ops > 0 {
            self.fail_ops -= 1;
            return Err(BusErr);
        }
        Ok(())
    }
}

impl Wire for Slave {
    type Err = BusErr;
    fn io_ready(&mut self) -> Result<bool, BusErr> {
        Ok(self.alive())
    }
    fn read_conf(&mut self, pos: u32) -> Result<u8, BusErr> {
        self.bus()?;
        Ok(match pos {
            0 => self.reg0,
            4..=7 => self.boot_gen.to_le_bytes()[(pos - 4) as usize],
            _ => 0,
        })
    }
    fn send_slave_intr(&mut self, mask: u8) -> Result<(), BusErr> {
        self.bus()?;
        if mask & 1 != 0 {
            if self.drop_intr > 0 {
                self.drop_intr -= 1;
            } else {
                self.intr_pending = true;
            }
        }
        Ok(())
    }
    fn read_token(&mut self) -> Result<u32, BusErr> {
        self.bus()?;
        Ok(u32::from(self.eng.rx.tokens()))
    }
    fn read_pkt_len(&mut self) -> Result<u32, BusErr> {
        self.bus()?;
        Ok(self.last_pkt)
    }
    fn write_packet(&mut self, frame: &[u8]) -> Result<(), BusErr> {
        self.bus()?;
        self.host_frames += 1;
        // the DMA writes the next armed buffer; with none armed the host broke the token rule
        let b = self.armed.pop_front().expect("the host wrote a frame with no slave buffer free (token overrun)");
        let len = frame.len().div_ceil(4) * 4;
        let buf = &mut self.bufs.rx[usize::from(b)];
        buf[..frame.len()].copy_from_slice(frame);
        if self.legacy && frame.len() > lichen_link::HEADER_LEN + 33 && frame.get(lichen_link::HEADER_LEN) == Some(&1) {
            buf[lichen_link::HEADER_LEN] ^= 0xFF;
        }
        buf[frame.len()..len].fill(0xEE);
        if self.lose_frames > 0 && frame.len() > lichen_link::HEADER_LEN {
            self.lose_frames -= 1;
            buf[lichen_link::HEADER_LEN] ^= 0xFF;
        }
        self.eng.rx_done(len as u16, true);
        if self.inline_service {
            self.service();
        }
        Ok(())
    }
    fn read_packet(&mut self, out: &mut [u8]) -> Result<(), BusErr> {
        self.bus()?;
        let (b, len) = self.inflight.take().expect("the host read with no frame queued");
        assert_eq!(out.len(), usize::from(len), "the host reads exactly the frame");
        out.copy_from_slice(&self.bufs.tx[usize::from(b)][..out.len()]);
        if self.lose_reads > 0 && out.len() > lichen_link::HEADER_LEN {
            self.lose_reads -= 1;
            out[lichen_link::HEADER_LEN] ^= 0xFF;
        }
        self.eng.tx_done();
        Ok(())
    }
}

struct Rig {
    s: Slave,
    h: Session,
    events: Vec<HostEvent>,
}

impl Rig {
    fn new() -> Rig {
        let mut r = Rig::without_slots();
        r.attach();
        r
    }

    /// As the kernel starts: the slots come only once the channel is agreed.
    fn without_slots() -> Rig {
        Rig { s: Slave::new(), h: Session::new(0x1234_5678), events: Vec::new() }
    }

    fn attach(&mut self) {
        // the kernel's PSRAM block, here a leaked box
        self.h.lora_attach(Box::leak(Box::new(Slots::new())));
    }

    fn step(&mut self) {
        self.s.now += 1;
        self.s.service();
        let now = self.s.now;
        self.h.poll(&mut self.s, now, now.wrapping_mul(2246822519).wrapping_add(7));
        while let Some(e) = self.h.pop_event() {
            self.events.push(e);
        }
    }

    fn run(&mut self, ms: u32) {
        for _ in 0..ms {
            self.step();
        }
    }

    fn until(&mut self, what: &str, limit_ms: u32, mut f: impl FnMut(&Rig) -> bool) {
        for _ in 0..limit_ms {
            if f(self) {
                return;
            }
            self.step();
        }
        panic!("timed out waiting for {what}; phase {:?} stats {:?}", self.h.phase(), self.h.stats());
    }

    fn up() -> Rig {
        let mut r = Rig::new();
        r.until("the link up", 500, |r| r.h.is_up());
        r
    }

    fn count(&self, f: impl Fn(&HostEvent) -> bool) -> usize {
        self.events.iter().filter(|e| f(e)).count()
    }
}

#[test]
fn the_kinds_agree_with_the_device() {
    assert_eq!((DIAG_LINE, DIAG_ECHO, DIAG_ECHO_REPLY), (D_LINE, D_ECHO, D_REPLY));
}

#[test]
fn hello_follows_a_resync_with_the_host_counters_zeroed() {
    let mut r = Rig::new();
    r.until("resynced", 500, |r| r.events.iter().any(|e| matches!(e, HostEvent::Resynced { .. })));
    assert_eq!(*r.h.counters(), crate::Counters::new(), "zeroed before HELLO");
    assert_eq!(r.h.stats().hello_sent, 0, "HELLO only after the resync");
    r.until("up", 500, |r| r.h.is_up());
    assert_eq!(r.events[0], HostEvent::Resynced { boot_gen: 42 });
    assert!(matches!(r.events[1], HostEvent::Up { peer_build: 0xAABB_CCDD }));
    assert_eq!((r.h.stats().resyncs, r.s.eng.stats.resyncs, r.s.eng.stats.up, r.s.reg0), (1, 1, 1, 1));
}

#[test]
fn a_lost_interrupt_retries_from_step_one() {
    let mut r = Rig::new();
    r.s.drop_intr = 2;
    r.until("up", 2000, |r| r.h.is_up());
    assert_eq!(r.h.stats().resync_timeouts, 2);
    assert_eq!(r.h.stats().resyncs, 3);
    assert_eq!(r.s.reg0, 1, "only one interrupt reached the C6");
}

#[test]
fn the_settle_wait_is_at_least_twenty_ms() {
    const { assert!(RESYNC_WAIT_MS >= 20) };
    let mut r = Rig::new();
    r.s.drop_intr = 1;
    r.until("probe", 100, |r| matches!(r.h.phase(), Phase::Settle { .. }));
    let t0 = r.s.now;
    r.until("the retry", 200, |r| matches!(r.h.phase(), Phase::WaitReady | Phase::Probe));
    assert!(r.s.now - t0 >= 20, "gave up after {} ms", r.s.now - t0);
}

#[test]
fn a_c6_that_is_still_booting_is_waited_for() {
    let mut r = Rig::new();
    r.s.reset_c6(700);
    r.until("up", 3000, |r| r.h.is_up());
    assert!(r.s.now >= 1000 + 700);
    assert_eq!(r.s.eng.stats.up, 1);
}

#[test]
fn a_reset_during_the_settle_wait_starts_again_from_step_one() {
    let mut r = Rig::new();
    r.until("settle", 100, |r| matches!(r.h.phase(), Phase::Settle { .. }));
    let old = r.s.boot_gen;
    r.s.reset_c6(0); // back at once: its generation differs, the interrupt died with the old boot
    r.until("up", 3000, |r| r.h.is_up());
    assert_eq!(r.h.stats().reboots_seen, 1);
    assert_eq!(r.count(|e| *e == HostEvent::Rebooted { boot_gen: r.s.boot_gen }), 1);
    assert_ne!(old, r.s.boot_gen);
    assert_eq!(r.s.reg0, 1);
}

#[test]
fn a_c6_reset_mid_session_resyncs_again_and_the_link_comes_back() {
    let mut r = Rig::up();
    r.h.request_diag(DIAG_ECHO, b"before").unwrap();
    r.until("echo", 200, |r| r.h.stats().echo_replies == 1);
    r.s.reset_c6(400);
    r.until("down", 2000, |r| r.h.stats().down >= 1);
    r.until("up again", 6000, |r| r.h.is_up() && r.s.eng.stats.up == 1);
    r.h.request_diag(DIAG_ECHO, b"after").unwrap();
    r.until("echo after", 200, |r| r.h.stats().echo_replies == 2);
    assert_eq!(r.h.echo(), b"after");
    // the host never counts a buffer the slave has not armed (its view lags, it never leads)
    assert!(r.h.counters().free_buffers() as usize <= r.s.armed.len());
}

#[test]
fn a_hung_c6_is_lost_after_the_loss_time_and_the_link_returns_with_it() {
    let mut r = Rig::up();
    r.s.frozen = true;
    r.until("peer lost", 8000, |r| r.count(|e| *e == HostEvent::Down(DownWhy::PeerLost)) == 1);
    r.s.frozen = false;
    r.until("up again", 3000, |r| r.h.is_up());
    assert_eq!(r.s.eng.stats.up, 2);
}

#[test]
fn diag_echo_round_trips_and_the_device_counts_a_wrong_kind() {
    let mut r = Rig::up();
    r.h.request_diag(DIAG_ECHO, b"abc").unwrap();
    r.until("echo", 200, |r| r.h.stats().echo_replies == 1);
    assert_eq!(r.h.echo(), b"abc");
    for kind in [0u8, 1, 3, 200] {
        let mut tries = 0;
        while r.h.request_diag(kind, b"x").is_err() {
            r.step();
            tries += 1;
            assert!(tries < 200);
        }
        r.run(20);
    }
    assert_eq!(r.s.eng.stats.diag_bad_kind, 4, "kinds 0, 1, 3 and 200");
    assert_eq!(r.h.stats().echo_replies, 1, "nothing answered");
    assert!(r.h.is_up());
}

#[test]
fn the_device_diag_line_arrives_once() {
    let mut r = Rig::up();
    r.s.eng.set_line(b"c6 up s=1 fw=aabbccdd");
    r.until("line", 200, |r| r.h.stats().lines == 1);
    assert_eq!(r.h.line(), b"c6 up s=1 fw=aabbccdd");
    r.run(50);
    assert_eq!(r.h.stats().lines, 1);
}

#[test]
fn backlight_set_and_get_are_read_back_over_the_link() {
    let mut r = Rig::up();
    r.h.request_backlight(&[BL_SET, 50, 0]).unwrap();
    r.until("set", 200, |r| r.h.stats().bl_replies == 1);
    assert_eq!(r.events.last(), Some(&HostEvent::Backlight([BL_SET | BL_REPLY, 0, 50, 0])));
    r.h.request_backlight(&[BL_GET]).unwrap();
    r.until("get", 200, |r| r.h.stats().bl_replies == 2);
    assert_eq!(r.events.last(), Some(&HostEvent::Backlight([BL_GET | BL_REPLY, 0, 50, 0])));
}

#[test]
fn a_burst_drains_the_ring_and_it_recovers() {
    let mut r = Rig::up();
    r.h.request_diag(DIAG_ECHO, b"x").unwrap();
    r.until("echo", 200, |r| r.h.stats().echo_replies == 1);
    let before = r.s.host_frames;
    r.h.request_burst(40);
    // the device does not run for a while: a pass writes at most 16 and the ring holds RX_BUFS, so it runs dry whatever
    // that constant is, then the host waits for the device to arm them again
    r.s.frozen = true;
    r.run(20);
    r.s.frozen = false;
    r.until("burst done", 500, |r| r.h.stats().burst_frames == 40);
    assert!(r.h.stats().token_stalls > 0, "the ring ran dry: {:?}", r.h.stats());
    assert_eq!(r.s.host_frames - before, 40);
    r.run(50);
    assert!(r.h.is_up(), "{:?}", r.h.stats());
    r.h.request_diag(DIAG_ECHO, b"after").unwrap();
    r.until("echo after the burst", 500, |r| r.h.stats().echo_replies == 2);
    assert!(r.h.counters().free_buffers() as usize <= r.s.armed.len(), "the host never leads the slave's ring");
}

#[test]
fn the_token_and_length_counters_wrap_and_the_session_does_not_notice() {
    let mut r = Rig::up();
    // more than 4096 host frames and more than 2^20 device bytes
    let mut sent = 0u32;
    let body = [0x5Au8; 250];
    for _ in 0..20_000 {
        if sent < 4300 && r.h.request_diag(DIAG_ECHO, &body).is_ok() {
            sent += 1;
        }
        r.step();
        if sent == 4300 && r.h.stats().echo_replies == 4300 {
            break;
        }
    }
    assert_eq!(r.h.stats().echo_replies, 4300, "{:?}", r.h.stats());
    assert!(r.h.stats().tx_frames > 4096);
    assert!(r.s.eng.stats.tx_bytes > 1 << 20);
    assert!(r.h.is_up());
    assert_eq!(r.h.stats().resyncs, 1, "no resync was needed");
}

#[test]
fn a_bus_error_restarts_from_step_one() {
    let mut r = Rig::up();
    r.s.fail_ops = 3;
    r.run(40);
    assert!(r.h.stats().bus_errors >= 1);
    r.until("up again", 3000, |r| r.h.is_up() && r.s.eng.stats.up == 2);
}

#[test]
fn a_burst_writes_a_bounded_number_of_frames_per_poll_even_when_the_c6_rearms_inline() {
    let mut r = Rig::up();
    r.h.request_diag(DIAG_ECHO, b"x").unwrap();
    r.until("echo", 200, |r| r.h.stats().echo_replies == 1);
    r.s.inline_service = true;
    r.h.request_burst(5000);
    let before = r.s.host_frames;
    r.step();
    let one_pass = r.s.host_frames - before;
    assert!(one_pass <= 16, "{one_pass} frames in one poll"); // the contract: a pass is short, whatever the constant
    assert!(one_pass > 0, "the burst started");
    r.until("burst done", 3000, |r| r.h.stats().burst_frames as u16 == BURST_MAX);
    assert_eq!(r.h.stats().burst_frames, u32::from(BURST_MAX), "capped at {BURST_MAX}, not 5000");
    r.run(200);
    assert!(r.h.is_up(), "{:?}", r.h.stats());
}

#[test]
fn a_burst_after_up_never_replays_hello() {
    let mut r = Rig::new();
    r.until("up", 500, |r| r.h.is_up());
    r.h.request_burst(5); // no session frame yet: nothing to replay
    r.run(100);
    assert_eq!(r.h.stats().burst_frames, 0, "HELLO is not replayed");
    r.h.request_diag(DIAG_ECHO, b"x").unwrap();
    r.until("echo", 200, |r| r.h.stats().echo_replies == 1);
    r.h.request_burst(5);
    r.until("burst", 200, |r| r.h.stats().burst_frames == 5);
}

#[test]
fn a_join_reaches_the_station_and_its_status_comes_back_as_an_event() {
    use lichen_link::wifi::{Creds, Request, StaState, Status};
    let mut r = Rig::up();
    assert!(r.h.wifi_on(), "the C6 engine offers the Wi-Fi channel");
    let c = Creds::new(b"lab", b"passphrase").unwrap();
    r.h.request_wifi(&Request::Join(c.clone())).unwrap();
    r.until("the join at the station", 200, |r| r.s.eng.stats.wifi_reqs == 1);
    assert_eq!(r.s.eng.take_wifi(), Some(Request::Join(c)));
    let st = Status { state: StaState::Up, channel: 11, rssi: -60, joins: 1, ..Status::OFF };
    r.s.eng.set_wifi_status(st);
    r.until("the status", 200, |r| r.h.stats().wifi_status == 1);
    assert_eq!(r.events.last(), Some(&HostEvent::Wifi(st)));
}

#[test]
fn a_newer_wifi_request_replaces_one_not_yet_sent() {
    use lichen_link::wifi::Request;
    let mut r = Rig::up();
    r.h.request_wifi(&Request::StatusReq).unwrap();
    r.h.request_wifi(&Request::Leave).unwrap();
    r.until("the request at the station", 200, |r| r.s.eng.stats.wifi_reqs == 1);
    r.run(50);
    assert_eq!(r.s.eng.stats.wifi_reqs, 1);
    assert_eq!(r.s.eng.take_wifi(), Some(Request::Leave));
}

fn eth(n: usize, tag: u8) -> Vec<u8> {
    let mut f: Vec<u8> = (0..n).map(|i| tag.wrapping_add(i as u8)).collect();
    f[12..14].copy_from_slice(&[0x86, 0xdd]);
    f
}

#[test]
fn ethernet_frames_cross_the_real_link_both_ways_in_order() {
    let mut r = Rig::up();
    assert!(r.h.net_on(), "the C6 engine offers the Ethernet channel with the station");
    r.s.eng.set_net_up(true);
    // host to radio
    let a = eth(1514, 1);
    r.h.net_send(&a).unwrap();
    assert_eq!(r.h.net_send(&eth(60, 2)), Err(ReqError::Busy), "one slot");
    r.until("the frame at the radio", 300, |r| r.s.eng.net_front(&r.s.bufs).is_some());
    assert_eq!(r.s.eng.net_front(&r.s.bufs), Some(&a[..]));
    r.s.eng.net_pop();
    // radio to host: two frames, the second waits for the host's single slot and credit
    let (b, c) = (eth(300, 3), eth(60, 4));
    assert!(r.s.eng.put_net(&b) && r.s.eng.put_net(&c));
    r.until("the first frame at the host", 300, |r| r.h.net_take().is_some());
    assert_eq!(r.h.net_take(), Some(&b[..]));
    r.run(50);
    assert_eq!(r.h.net_take(), Some(&b[..]), "the slot holds it until released, the second waits");
    r.h.net_release();
    r.until("the second frame", 300, |r| r.h.net_take().is_some());
    assert_eq!(r.h.net_take(), Some(&c[..]));
    r.h.net_release();
    assert_eq!(r.h.stats().net_dropped + r.h.stats().net_bad, 0);
    assert_eq!(r.count(|e| *e == HostEvent::NetFrame), 2);
}

#[test]
fn not_up_reaches_the_host_once_and_a_bad_frame_is_refused_before_it_is_sent() {
    let mut r = Rig::up();
    assert_eq!(r.h.net_send(&[0u8; 13]), Err(ReqError::TooLong));
    r.h.net_send(&eth(60, 1)).unwrap();
    r.until("a signal", 300, |r| r.count(|e| *e == HostEvent::NetNotUp) == 1);
    r.run(50);
    assert_eq!(r.count(|e| *e == HostEvent::NetNotUp), 1);
    assert!(r.h.net_take().is_none());
}

#[test]
fn a_new_session_forgets_the_frames_of_the_old_one() {
    let mut r = Rig::up();
    r.s.eng.set_net_up(true);
    r.s.eng.put_net(&eth(60, 1));
    r.until("the frame", 300, |r| r.h.net_take().is_some());
    r.s.reset_c6(100);
    r.until("down", 5000, |r| !r.h.is_up());
    r.until("up again", 5000, |r| r.h.is_up());
    r.s.eng.set_net_up(true);
    r.h.net_release();
    assert!(r.h.net_take().is_none());
    r.s.eng.put_net(&eth(60, 2));
    r.until("a frame after the reset", 500, |r| r.h.net_take().is_some());
    assert_eq!(r.h.net_take(), Some(&eth(60, 2)[..]));
}

/// Steps until the radio's thread would see the scan request.
fn scan_at_radio(r: &mut Rig) {
    for _ in 0..300 {
        if r.s.eng.take_scan() {
            return;
        }
        r.step();
    }
    panic!("the scan never reached the radio");
}

fn ap(name: &[u8], rssi: i8) -> lichen_link::wifi::ScanEntry {
    lichen_link::wifi::ScanEntry::new(name, [2, 0, 0, 0, 0, 1], 6, rssi, lichen_link::wifi::Auth::Wpa2).unwrap()
}

#[test]
fn a_scan_goes_to_the_radio_and_its_pages_come_back_as_one_list() {
    use lichen_link::wifi::ScanStatus;
    let mut r = Rig::up();
    r.h.request_scan().unwrap();
    assert_eq!(r.h.request_scan(), Err(ReqError::Busy));
    scan_at_radio(&mut r);
    let found: Vec<_> = (0..14i8).map(|i| ap(&[b'a' + i as u8], -30 - i)).collect();
    r.s.eng.put_scan(&found);
    r.until("the list", 500, |r| r.count(|e| *e == HostEvent::WifiScan(ScanStatus::Done)) == 1);
    let got: Vec<_> = r.h.scan().iter().map(|e| (e.ssid().to_vec(), e.rssi)).collect();
    assert_eq!(got.len(), 14);
    assert_eq!(got[0], (b"a".to_vec(), -30), "strongest first, as sent");
    assert_eq!(got[13], (b"n".to_vec(), -43));
    // and a second scan, after its pause, starts a fresh list
    r.run(lichen_c6_sdio::engine::SCAN_PAUSE_MS);
    r.h.request_scan().unwrap();
    scan_at_radio(&mut r);
    r.s.eng.put_scan(&found[..2]);
    r.until("the second list", 500, |r| r.count(|e| matches!(e, HostEvent::WifiScan(_))) == 2);
    assert_eq!(r.h.scan().len(), 2);
}

#[test]
fn a_scan_during_a_join_comes_back_busy_and_a_pending_join_is_not_lost() {
    use lichen_link::wifi::{Creds, Request, ScanStatus, StaState, Status};
    let mut r = Rig::up();
    r.s.eng.set_wifi_status(Status { state: StaState::Joining, ..Status::OFF });
    r.run(50);
    r.h.request_wifi(&Request::Join(Creds::new(b"lab", b"passphrase").unwrap())).unwrap();
    r.h.request_scan().unwrap();
    r.until("busy", 500, |r| r.count(|e| *e == HostEvent::WifiScan(ScanStatus::Busy)) == 1);
    assert!(r.h.scan().is_empty());
    assert!(!r.s.eng.take_scan(), "the radio never saw the scan");
    r.until("the join at the station", 300, |r| r.s.eng.stats.wifi_reqs >= 1);
    assert!(matches!(r.s.eng.take_wifi(), Some(Request::Join(_))));
}

#[test]
fn a_radio_fault_is_reported_and_the_list_is_empty() {
    use lichen_link::wifi::ScanStatus;
    let mut r = Rig::up();
    r.h.request_scan().unwrap();
    scan_at_radio(&mut r);
    r.s.eng.put_scan_fault();
    r.until("fault", 300, |r| r.count(|e| *e == HostEvent::WifiScan(ScanStatus::Fault)) == 1);
    assert!(r.h.scan().is_empty());
}

#[test]
fn a_scan_dropped_because_the_radio_was_switched_off_never_leaves() {
    let mut r = Rig::up();
    r.h.request_scan().unwrap();
    r.h.drop_scan();
    r.run(200);
    assert!(!r.s.eng.take_scan());
    assert_eq!(r.h.request_scan(), Ok(()), "nothing waits any more");
}

#[test]
fn an_ethernet_frame_dropped_because_the_radio_was_switched_off_never_leaves() {
    let mut r = Rig::up();
    r.h.net_send(&eth(64, 1)).unwrap();
    r.h.drop_net_tx();
    r.run(200);
    assert_eq!(r.h.stats().net_tx, 0);
}

#[test]
fn what_waits_for_the_radio_does_not_survive_a_link_loss() {
    let mut r = Rig::new();
    r.h.request_scan().unwrap();
    r.h.net_send(&eth(64, 1)).unwrap();
    // the link is found dead before either has left
    r.s.fail_ops = 1;
    r.until("the link up", 6000, |r| r.h.is_up());
    r.run(300);
    assert!(r.h.stats().bus_errors > 0);
    assert!(!r.s.eng.take_scan(), "the scan of the lost link");
    assert_eq!(r.h.stats().net_tx, 0, "the frame of the lost link");
}

#[test]
#[allow(unsafe_code)]
fn init_in_place_matches_new() {
    // A session written into dirty memory must equal one built by value, field for field as far as it shows.
    let mut slot: Box<core::mem::MaybeUninit<Session>> = Box::new(core::mem::MaybeUninit::uninit());
    // SAFETY: the slot is valid, aligned and written whole by init_in_place before any read.
    let placed = unsafe {
        slot.as_mut_ptr().cast::<u8>().write_bytes(0xA5, core::mem::size_of::<Session>());
        Session::init_in_place(slot.as_mut_ptr(), 0x4C4B_0001);
        slot.assume_init_ref()
    };
    let built = Session::new(0x4C4B_0001);
    assert_eq!(placed.phase(), built.phase());
    assert_eq!(placed.is_up(), built.is_up());
    assert_eq!(placed.line(), built.line());
    assert_eq!(placed.echo(), built.echo());
    assert_eq!(placed.stats(), built.stats());
    assert_eq!(placed.counters(), built.counters());
    assert_eq!(placed.tracking_for_test(), built.tracking_for_test());
    #[cfg(feature = "wifi-scan")]
    assert!(placed.scan().is_empty());
}

#[cfg(feature = "bt")]
mod bt;
mod lora;

#[test]
fn a_device_that_predates_minor_three_is_reached_after_two_silent_hellos() {
    let mut r = Rig::new();
    r.s.legacy = true;
    r.until("up on the minor-2 contract", 20_000, |r| r.h.is_up());
    assert!(r.h.compat(), "the link runs on the minor-2 HELLO");
    assert!(r.h.stats().hello_sent > crate::session::COMPAT_AFTER as u32, "full HELLOs went unanswered first");
    // the model device answers minor 4 even to a compat HELLO, so the link restarts once as a full one first
    assert!(r.h.stats().compat_flips >= 1);
}

#[test]
fn a_current_device_never_sees_the_compat_form_and_a_reboot_into_one_returns_to_the_full_contract() {
    let mut r = Rig::up();
    assert!(!r.h.compat());
    assert_eq!(r.h.stats().compat_flips, 0);
    // the C6 is replaced by an image that predates minor 3, then by a current one again
    r.s.legacy = true;
    r.s.reset_c6(200);
    r.until("back up on compat", 30_000, |r| r.h.is_up() && r.h.compat());
    r.s.legacy = false;
    r.s.reset_c6(200);
    r.until("back up on the full contract", 30_000, |r| r.h.is_up() && !r.h.compat());
}

#[test]
fn a_current_device_that_missed_the_first_hellos_does_not_stay_on_compat() {
    let mut r = Rig::new();
    r.h.force_compat_for_test();
    r.until("up", 5_000, |r| r.h.is_up());
    assert!(!r.h.compat(), "the device answered minor 4: the full HELLO follows");
}

#[test]
fn a_second_silent_episode_in_one_boot_does_not_leave_a_current_device_on_compat() {
    let mut r = Rig::new();
    r.h.force_compat_for_test();
    r.until("full link after the first bounce", 5_000, |r| r.h.is_up() && !r.h.compat());
    // the device goes silent without a reboot: the host loses it and falls back to the compat HELLO
    r.s.frozen = true;
    r.until("peer lost", 8_000, |r| r.count(|e| *e == HostEvent::Down(DownWhy::PeerLost)) == 1);
    r.s.legacy = true;
    r.s.frozen = false;
    r.until("compat form again", 30_000, |r| r.h.compat());
    r.s.legacy = false;
    r.until("full link again", 30_000, |r| r.h.is_up() && !r.h.compat());
}

#[test]
fn a_compat_session_with_a_current_device_ends_on_the_full_contract() {
    let mut r = Rig::new();
    // a device that drops the full HELLO yet answers a compat one with minor 4: it bounces once, goes silent twice,
    // and is then accepted on compat (it already bounced)
    r.s.legacy = true;
    r.h.force_compat_for_test();
    r.until("up on compat after the bounce", 30_000, |r| r.h.is_up() && r.h.compat());
    // the session is lost and the device is a current one again: the next HELLO must be the full one
    r.s.frozen = true;
    r.until("peer lost", 8_000, |r| r.count(|e| *e == HostEvent::Down(DownWhy::PeerLost)) >= 1);
    r.s.legacy = false;
    r.s.frozen = false;
    r.until("full contract", 30_000, |r| r.h.is_up() && !r.h.compat());
}
