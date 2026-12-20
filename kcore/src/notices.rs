//! The notices of background apps (#880, system NOTIFY_SET and NOTIFY_GET): one count per process, for the shell's strip (the
//! unread messages of a mesh app). Pure and bounded: `NOTICES_MAX` processes at a time, no text, nothing a remote sender can
//! put there (the app decides its count; the shell decides what it says), and no entry outlives the connection that set it,
//! so a process that ends takes its notice with it.
use lichen_abi::svc::system::{Notice, NOTICES_MAX};
use lichen_abi::{err, Errno};

#[derive(Clone, Copy)]
struct Slot {
    pid: u32,
    /// The connection the last SET came on: its end clears the notice.
    conn: u8,
    count: u16,
}

pub struct Notices {
    slots: [Option<Slot>; NOTICES_MAX],
}

impl Default for Notices {
    fn default() -> Self {
        Self::new()
    }
}

impl Notices {
    pub const fn new() -> Self {
        Notices { slots: [None; NOTICES_MAX] }
    }

    /// Process `pid` says `count` (0 takes its notice away). ENOSPC when `NOTICES_MAX` other processes hold one; a process
    /// that already holds one always may change or clear it.
    pub fn set(&mut self, pid: u32, conn: u8, count: u16) -> Result<(), Errno> {
        let own = self.slots.iter().position(|s| s.is_some_and(|s| s.pid == pid));
        if count == 0 {
            if let Some(i) = own {
                self.slots[i] = None;
            }
            return Ok(());
        }
        let at = own.or_else(|| self.slots.iter().position(Option::is_none)).ok_or(err::ENOSPC)?;
        self.slots[at] = Some(Slot { pid, conn, count });
        Ok(())
    }

    /// The `index`th notice, in the order they were first set (a freed place is filled by the next newcomer).
    pub fn get(&self, index: u8) -> Option<Notice> {
        self.slots
            .iter()
            .flatten()
            .nth(usize::from(index))
            .map(|s| Notice { pid: s.pid, count: s.count })
    }

    /// A connection ended: the notices set on it go.
    pub fn conn_closed(&mut self, conn: u8) {
        for s in &mut self.slots {
            if s.is_some_and(|s| s.conn == conn) {
                *s = None;
            }
        }
    }

    pub fn len(&self) -> usize {
        self.slots.iter().flatten().count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;


    #[test]
    fn a_process_has_one_notice_that_it_changes_and_clears() {
        let mut n = Notices::new();
        n.set(10, 1, 3).unwrap();
        n.set(10, 1, 5).unwrap();
        assert_eq!((n.len(), n.get(0)), (1, Some(Notice { pid: 10, count: 5 })));
        n.set(10, 1, 0).unwrap();
        assert!(n.is_empty() && n.get(0).is_none());
        // clearing what was never set is fine
        assert_eq!(n.set(11, 2, 0), Ok(()));
    }

    #[test]
    fn at_most_notices_max_processes_hold_one_and_a_holder_is_never_locked_out() {
        let mut n = Notices::new();
        for p in 0..NOTICES_MAX as u32 {
            n.set(100 + p, p as u8, 1).unwrap();
        }
        assert_eq!(n.set(999, 9, 1), Err(err::ENOSPC));
        assert_eq!(n.len(), NOTICES_MAX, "the refused one left nothing behind");
        n.set(101, 1, 9).unwrap();
        n.set(101, 1, 0).unwrap();
        // the freed place goes to the next one that asks
        n.set(999, 9, 4).unwrap();
        assert_eq!(n.len(), NOTICES_MAX);
        let all: Vec<_> = (0..NOTICES_MAX as u8).filter_map(|i| n.get(i)).map(|x| x.pid).collect();
        assert!(all.contains(&999) && !all.contains(&101), "{all:?}");
        assert_eq!(n.get(NOTICES_MAX as u8), None);
    }

    #[test]
    fn a_notice_does_not_outlive_the_connection_that_set_it() {
        let mut n = Notices::new();
        n.set(10, 1, 3).unwrap();
        n.set(11, 2, 4).unwrap();
        // another connection of the same process closing leaves it alone
        n.conn_closed(7);
        assert_eq!(n.len(), 2);
        n.conn_closed(1);
        assert_eq!((n.len(), n.get(0).map(|x| x.pid)), (1, Some(11)));
        // a later SET on a new connection moves the notice to it
        n.set(11, 5, 4).unwrap();
        n.conn_closed(2);
        assert_eq!(n.len(), 1);
        n.conn_closed(5);
        assert!(n.is_empty());
    }

    #[test]
    fn the_largest_count_fits() {
        let mut n = Notices::new();
        n.set(1, 1, u16::MAX).unwrap();
        assert_eq!(n.get(0).unwrap().count, u16::MAX);
    }
}
