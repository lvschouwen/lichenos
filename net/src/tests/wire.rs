//! In-memory Ethernet wire between the stack under test and the scripted peer.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::vec::Vec;

use crate::dev::Link;

type Filter = std::boxed::Box<dyn FnMut(&[u8]) -> bool>;

#[derive(Default)]
pub struct Wire {
    pub to_peer: VecDeque<Vec<u8>>,
    pub to_host: VecDeque<Vec<u8>>,
    pub up: bool,
    /// Drops host -> peer frames for which it returns true.
    pub drop_to_peer: Option<Filter>,
    pub sent_by_host: usize,
}

pub type W = Rc<RefCell<Wire>>;

pub fn new_wire() -> W {
    Rc::new(RefCell::new(Wire { up: true, ..Wire::default() }))
}

pub struct HostLink(pub W);

impl Link for HostLink {
    fn up(&self) -> bool {
        self.0.borrow().up
    }
    fn mtu(&self) -> usize {
        1514
    }
    fn recv(&mut self, buf: &mut [u8]) -> Option<usize> {
        let f = self.0.borrow_mut().to_host.pop_front()?;
        let n = f.len().min(buf.len());
        buf[..n].copy_from_slice(&f[..n]);
        Some(n)
    }
    fn send(&mut self, frame: &[u8]) -> bool {
        let mut w = self.0.borrow_mut();
        if !w.up {
            return false;
        }
        w.sent_by_host += 1;
        let mut drop = false;
        if let Some(f) = w.drop_to_peer.as_mut() {
            drop = f(frame);
        }
        if !drop {
            w.to_peer.push_back(frame.to_vec());
        }
        true
    }
}
