//! Two in-kernel services behind the router's one `Services` (#757, #630, #633): every entry goes to the first
//! service whose `exists` names the id, `a` before `b`; `poll` asks both. Nest it for more: `Pair<Pair<A, B>, C>`.
//! The services must name disjoint ids (an id both claim only ever reaches `a`).
use crate::ipc::{ConnInfo, Moved, Services, SvcEvent, SvcOut, MSG_MAX};

pub struct Pair<A, B> {
    pub a: A,
    pub b: B,
}

impl<A, B> Pair<A, B> {
    pub const fn new(a: A, b: B) -> Self {
        Pair { a, b }
    }
}

impl<A: Services, B: Services> Services for Pair<A, B> {
    fn exists(&self, service: u16) -> bool {
        self.a.exists(service) || self.b.exists(service)
    }

    fn call(
        &mut self,
        svc: u16,
        c: &ConnInfo,
        buf: &mut [u8; MSG_MAX],
        len: usize,
        moved: Moved,
        oneway: bool,
    ) -> SvcOut {
        if self.a.exists(svc) {
            self.a.call(svc, c, buf, len, moved, oneway)
        } else {
            self.b.call(svc, c, buf, len, moved, oneway)
        }
    }

    fn cancel(&mut self, svc: u16, p: usize) -> Moved {
        if self.a.exists(svc) {
            self.a.cancel(svc, p)
        } else {
            self.b.cancel(svc, p)
        }
    }

    fn closed(&mut self, svc: u16, c: &ConnInfo) {
        if self.a.exists(svc) {
            self.a.closed(svc, c)
        } else {
            self.b.closed(svc, c)
        }
    }

    fn rejected(&mut self, svc: u16, give: Moved) {
        if self.a.exists(svc) {
            self.a.rejected(svc, give)
        } else {
            self.b.rejected(svc, give)
        }
    }

    fn poll(&mut self, each: &mut dyn FnMut(u16, SvcEvent)) {
        self.a.poll(each);
        self.b.poll(each);
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::ipc::NoServices;
    use lichen_abi::err;
    use std::vec::Vec;

    /// Answers calls on `id` with a reply of length `id`; records what reached it.
    struct One {
        id: u16,
        seen: Vec<(&'static str, u16)>,
    }

    impl Services for One {
        fn exists(&self, service: u16) -> bool {
            service == self.id
        }
        fn call(&mut self, svc: u16, _: &ConnInfo, _: &mut [u8; MSG_MAX], _: usize, _: Moved, _: bool) -> SvcOut {
            self.seen.push(("call", svc));
            SvcOut::Reply { len: self.id as u32, give: Moved::NONE }
        }
        fn cancel(&mut self, svc: u16, _: usize) -> Moved {
            self.seen.push(("cancel", svc));
            Moved::NONE
        }
        fn closed(&mut self, svc: u16, _: &ConnInfo) {
            self.seen.push(("closed", svc));
        }
        fn rejected(&mut self, svc: u16, _: Moved) {
            self.seen.push(("rejected", svc));
        }
        fn poll(&mut self, each: &mut dyn FnMut(u16, SvcEvent)) {
            each(self.id, SvcEvent::Signal { conn: self.id as u8 });
        }
    }

    fn one(id: u16) -> One {
        One { id, seen: Vec::new() }
    }

    const C: ConnInfo = ConnInfo { conn: 0, client: 0, pid: 1, badge: 0, caps: 0 };

    #[test]
    fn each_entry_reaches_the_service_that_names_the_id_and_nesting_works() {
        let mut p = Pair::new(Pair::new(one(1), one(5)), one(3));
        assert!(p.exists(1) && p.exists(3) && p.exists(5) && !p.exists(2));
        let mut buf = [0u8; MSG_MAX];
        for id in [1u16, 3, 5] {
            assert_eq!(
                p.call(id, &C, &mut buf, 0, Moved::NONE, false),
                SvcOut::Reply { len: id as u32, give: Moved::NONE }
            );
            p.cancel(id, 0);
            p.closed(id, &C);
            p.rejected(id, Moved::NONE);
        }
        let all = ["call", "cancel", "closed", "rejected"];
        for (s, id) in [(&p.a.a, 1), (&p.a.b, 5), (&p.b, 3)] {
            assert_eq!(s.seen, all.map(|w| (w, id)));
        }
        let mut polled = Vec::new();
        p.poll(&mut |svc, _| polled.push(svc));
        assert_eq!(polled, [1, 5, 3]);
    }

    #[test]
    fn an_id_neither_names_goes_to_b_which_refuses_it() {
        let mut p = Pair::new(one(1), NoServices);
        let mut buf = [0u8; MSG_MAX];
        assert_eq!(p.call(9, &C, &mut buf, 0, Moved::NONE, false), SvcOut::Fail(err::ENOENT));
        assert!(p.a.seen.is_empty());
    }
}
