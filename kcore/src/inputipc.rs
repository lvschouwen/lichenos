//! The input service on the IPC router (#633, `svc::id::INPUT`): `InputSvc` behind `ipc::Services`. One client per
//! process (`ConnInfo.pid`); a process is connected at its first call, disconnected when its connection closes.
//! The kernel's serve pass feeds it: `update` with the compositor's focus owner and the clock, `feed` with the keyboard
//! driver's raw events; the router's `poll` then signals each client with events waiting (signal then pull).
//!
//! Replies go out at the version the request names (`msg`); a version outside the protocol's range is ENOTSUP, a
//! malformed request or an op this server does not know EINVAL. The service takes no handle: a call that carries one
//! fails with EINVAL, which hands it back to the caller. A process has one connection (a second is EBUSY), because
//! the client is the pid while closing and signalling are per connection. When the last client goes the keyboard's
//! state is forgotten (its releases would never come), so a later client starts clean.
use crate::input::Raw;
use crate::inputsvc::{ClientId, Error, InputSvc, Keymap, Outcome};
use crate::ipc::{ConnInfo, Moved, Services, SvcEvent, SvcOut, MSG_MAX};
use lichen_abi::err;
use lichen_abi::msg::{decode, encode_at};
use lichen_abi::svc::id;
use lichen_abi::svc::input::{Reply, Request};
use lichen_abi::wire::WireError;

pub struct InputIpc<K: Keymap, const C: usize> {
    svc: InputSvc<K, C>,
    now_ms: u32,
    owner: Option<ClientId>,
}

impl<K: Keymap, const C: usize> InputIpc<K, C> {
    pub fn new(keymap: K) -> Self {
        Self { svc: InputSvc::new(keymap), now_ms: 0, owner: None }
    }

    /// Processes connected now.
    pub fn clients(&self) -> usize {
        self.svc.clients()
    }

    pub fn stats(&self) -> crate::inputsvc::Stats {
        self.svc.stats()
    }

    /// The serve pass's clock and the compositor's focus owner (a pid); focus changes and hold-Esc are handled now.
    pub fn update(&mut self, now_ms: u32, owner: Option<ClientId>) -> Outcome {
        self.now_ms = now_ms;
        self.owner = owner;
        self.svc.poll(now_ms, owner)
    }

    /// The driver's queue lost events: a release may be among them, so no key is believed down any more.
    pub fn keys_lost(&mut self) {
        self.svc.reset_keys();
    }

    /// One raw event from the keyboard driver.
    pub fn feed(&mut self, e: Raw) {
        self.svc.feed(e, self.now_ms, self.owner);
    }

    /// An event the kernel has used itself: no client gets it.
    pub fn feed_used(&mut self, e: Raw) {
        self.svc.feed_used(e, self.now_ms, self.owner);
    }
}

impl<K: Keymap, const C: usize> Services for InputIpc<K, C> {
    fn exists(&self, service: u16) -> bool {
        service == id::INPUT
    }

    fn call(
        &mut self,
        _svc: u16,
        c: &ConnInfo,
        buf: &mut [u8; MSG_MAX],
        len: usize,
        moved: Moved,
        oneway: bool,
    ) -> SvcOut {
        // Every request has a reply and the service never takes the caller's handle: a failure hands it back.
        if oneway {
            return SvcOut::Fail(err::ENOTSUP);
        }
        if moved.is_some() {
            return SvcOut::Fail(err::EINVAL);
        }
        let (h, req) = match decode::<Request>(&buf[..len]) {
            Ok((h, Ok(r))) => (h, r),
            Err(WireError::Version) => return SvcOut::Fail(err::ENOTSUP),
            _ => return SvcOut::Fail(err::EINVAL),
        };
        match self.svc.connect_tagged(c.pid, c.conn) {
            Ok(()) => {}
            // The same process on another connection: closing and signalling are per connection, the client is the pid.
            Err(Error::Exists) if self.svc.tag(c.pid) == Some(c.conn) => {}
            Err(_) => return SvcOut::Fail(err::EBUSY),
        }
        let Ok(reply): Result<Reply, _> = self.svc.request(c.pid, req, self.now_ms, self.owner) else {
            return SvcOut::Fail(err::EINVAL);
        };
        match encode_at(&reply, h.version, h.txn, buf) {
            Ok(n) => SvcOut::Reply { len: n as u32, give: Moved::NONE },
            Err(_) => SvcOut::Fail(err::EINVAL),
        }
    }

    fn cancel(&mut self, _svc: u16, _p: usize) -> Moved {
        Moved::NONE
    }

    fn closed(&mut self, _svc: u16, c: &ConnInfo) {
        // A refused second connection closing is not the client's.
        if self.svc.tag(c.pid) == Some(c.conn) {
            self.svc.closed(c.pid);
        }
        if self.svc.clients() == 0 {
            self.svc.reset_keys();
            self.owner = None;
        }
    }

    fn rejected(&mut self, _svc: u16, _give: Moved) {}

    fn poll(&mut self, each: &mut dyn FnMut(u16, SvcEvent)) {
        while let Some((_, conn)) = self.svc.take_ready_tagged() {
            each(id::INPUT, SvcEvent::Signal { conn });
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::input::{KeyEvent, Origin};
    use crate::keymap::Badge;
    use lichen_abi::msg::{encode, HEADER_LEN};
    use lichen_abi::svc::input::{tag, Event, KeyAction};
    use std::vec::Vec;

    fn conn(pid: u32, n: u8) -> ConnInfo {
        ConnInfo { conn: n, client: 0, pid, badge: 0, caps: 0 }
    }

    fn call(s: &mut InputIpc<Badge, 4>, c: &ConnInfo, r: Request) -> Result<Reply, isize> {
        let mut buf = [0u8; MSG_MAX];
        let n = encode(&r, 7, &mut buf).unwrap();
        match s.call(id::INPUT, c, &mut buf, n, Moved::NONE, false) {
            SvcOut::Reply { len, .. } => {
                let (h, p) = decode::<Reply>(&buf[..len as usize]).unwrap();
                assert_eq!((h.txn, h.op), (7, h.op));
                Ok(p.unwrap())
            }
            SvcOut::Fail(e) => Err(e),
            SvcOut::Hold => panic!("held"),
        }
    }

    fn key(code: u8, pressed: bool, t: u32) -> Raw {
        Raw::Key(KeyEvent { code, pressed, origin: Origin::Hand, t_ms: t })
    }

    fn signals(s: &mut InputIpc<Badge, 4>) -> Vec<u8> {
        let mut v = Vec::new();
        s.poll(&mut |svc, e| {
            assert_eq!(svc, id::INPUT);
            if let SvcEvent::Signal { conn } = e {
                v.push(conn)
            }
        });
        v
    }

    #[test]
    fn a_focused_process_is_signalled_pulls_its_keys_and_an_unfocused_one_sees_none() {
        let mut s = InputIpc::<Badge, 4>::new(Badge);
        let (a, b) = (conn(10, 3), conn(11, 5));
        s.update(100, Some(10));
        assert_eq!(call(&mut s, &a, Request::Focus), Ok(Reply::Focus { granted: true }));
        assert_eq!(call(&mut s, &b, Request::Focus), Ok(Reply::Focus { granted: false }));
        s.feed(key(0x16, true, 1000)); // q
        s.feed(key(0x16, false, 1010));
        assert_eq!(signals(&mut s), [3], "only A's connection (3) is signalled");
        assert_eq!(signals(&mut s), Vec::<u8>::new(), "once");
        let Ok(Reply::Next(Some(Event::Key(k)))) = call(&mut s, &a, Request::NextEvent) else { panic!() };
        assert_eq!((k.action, k.text), (KeyAction::Down, 'q' as u32));
        assert_eq!(call(&mut s, &b, Request::NextEvent), Ok(Reply::Next(None)));
    }

    #[test]
    fn a_version_outside_the_range_is_enotsup_and_garbage_is_einval() {
        let mut s = InputIpc::<Badge, 4>::new(Badge);
        let mut buf = [0u8; MSG_MAX];
        let n = encode(&Request::Focus, 1, &mut buf).unwrap();
        buf[2] = 9; // header version byte
        assert_eq!(s.call(id::INPUT, &conn(1, 0), &mut buf, n, Moved::NONE, false), SvcOut::Fail(err::ENOTSUP));
        let mut junk = [0u8; MSG_MAX];
        assert_eq!(
            s.call(id::INPUT, &conn(1, 0), &mut junk, HEADER_LEN, Moved::NONE, false),
            SvcOut::Fail(err::EINVAL)
        );
    }

    #[test]
    fn a_oneway_call_is_refused_and_a_closed_connection_forgets_its_process() {
        let mut s = InputIpc::<Badge, 4>::new(Badge);
        let c = conn(20, 1);
        let mut buf = [0u8; MSG_MAX];
        let n = encode(&Request::Focus, 1, &mut buf).unwrap();
        assert_eq!(s.call(id::INPUT, &c, &mut buf, n, Moved::NONE, true), SvcOut::Fail(err::ENOTSUP));
        assert_eq!(s.clients(), 0);
        call(&mut s, &c, Request::Focus).unwrap();
        assert_eq!(s.clients(), 1);
        s.closed(id::INPUT, &c);
        assert_eq!(s.clients(), 0);
    }

    #[test]
    fn a_call_carrying_a_handle_fails_so_the_router_hands_it_back() {
        let mut s = InputIpc::<Badge, 4>::new(Badge);
        let mut buf = [0u8; MSG_MAX];
        let n = encode(&Request::Focus, 1, &mut buf).unwrap();
        let moved = Moved { kind: 1, object: 3, rights: 1 };
        assert_eq!(s.call(id::INPUT, &conn(1, 0), &mut buf, n, moved, false), SvcOut::Fail(err::EINVAL));
        assert_eq!(s.clients(), 0, "and nothing was connected for it");
    }

    #[test]
    fn a_second_connection_of_a_process_is_refused_and_the_first_survives_its_close() {
        let mut s = InputIpc::<Badge, 4>::new(Badge);
        s.update(100, Some(10));
        let (first, second) = (conn(10, 1), conn(10, 2));
        assert_eq!(call(&mut s, &first, Request::Focus), Ok(Reply::Focus { granted: true }));
        assert_eq!(call(&mut s, &second, Request::Focus), Err(err::EBUSY));
        s.closed(id::INPUT, &second);
        assert_eq!(s.clients(), 1, "the refused connection closing does not take the client");
        s.feed(key(0x16, true, 1000));
        assert_eq!(signals(&mut s), [1]);
        assert!(matches!(call(&mut s, &first, Request::NextEvent), Ok(Reply::Next(Some(Event::Key(_))))));
    }

    #[test]
    fn a_restart_after_the_last_close_starts_with_clean_keys() {
        let mut s = InputIpc::<Badge, 4>::new(Badge);
        let a = conn(10, 1);
        s.update(100, Some(10));
        call(&mut s, &a, Request::Focus).unwrap();
        s.feed(key(0x01, true, 1000)); // Esc down
        s.feed(key(0x29, true, 1010)); // left shift down
        s.closed(id::INPUT, &a); // the keyboard stops with the last client; the releases never arrive
        s.update(9000, Some(10));
        call(&mut s, &a, Request::Focus).unwrap();
        assert!(!s.update(9100, Some(10)).reclaim, "the old Esc hold is gone");
        s.feed(key(0x16, true, 9200));
        let Ok(Reply::Next(Some(Event::Key(k)))) = call(&mut s, &a, Request::NextEvent) else { panic!() };
        assert_eq!((k.text, k.mods), ('q' as u32, 0), "no stuck Shift");
    }

    #[test]
    fn lost_keyboard_events_leave_no_key_held_for_the_app_or_the_modifiers() {
        let mut s = InputIpc::<Badge, 4>::new(Badge);
        let a = conn(10, 1);
        s.update(100, Some(10));
        call(&mut s, &a, Request::Focus).unwrap();
        s.feed(key(0x29, true, 1000)); // left shift down, its release is lost with the queue
        s.feed(key(0x16, true, 1010)); // q down
        s.keys_lost();
        s.feed(key(0x16, true, 2000));
        let mut v = Vec::new();
        while let Ok(Reply::Next(Some(Event::Key(k)))) = call(&mut s, &a, Request::NextEvent) {
            v.push((k.action, k.text, k.mods));
        }
        let ups = v.iter().filter(|e| e.0 == KeyAction::Up).count();
        assert_eq!(ups, 2, "shift and q are released for the app: {v:?}");
        assert_eq!(v.last(), Some(&(KeyAction::Down, 'q' as u32, 0)), "no stuck Shift afterwards");
    }

    #[test]
    fn the_client_table_is_bounded() {
        let mut s = InputIpc::<Badge, 4>::new(Badge);
        for pid in 0..4 {
            call(&mut s, &conn(pid, 0), Request::Focus).unwrap();
        }
        assert_eq!(call(&mut s, &conn(9, 0), Request::Focus), Err(err::EBUSY));
        // a process that is connected already still works
        assert!(call(&mut s, &conn(2, 0), Request::NextEvent).is_ok());
    }

    #[test]
    fn hold_esc_is_reported_by_update_with_the_badge_layout() {
        let mut s = InputIpc::<Badge, 4>::new(Badge);
        let a = conn(10, 0);
        s.update(100, Some(10));
        call(&mut s, &a, Request::Focus).unwrap();
        s.update(1000, Some(10));
        s.feed(key(0x01, true, 1000));
        assert!(!s.update(2500, Some(10)).reclaim);
        assert!(s.update(3000, Some(10)).reclaim);
    }

    #[test]
    fn tags_in_the_events_are_what_the_protocol_defines() {
        assert_eq!((tag::KEY, tag::FOCUS_GAINED, tag::FOCUS_LOST), (1, 2, 3));
    }
}
