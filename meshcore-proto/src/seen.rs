//! The seen-table that stops a flood (`SimpleMeshTables`): the hashes of the last `N` packets in a ring; a packet whose
//! hash is in it was handled and is not routed or delivered again, whichever route it came by.
use crate::packet::Packet;
use crate::MAX_HASH_SIZE;

pub struct SeenTable<const N: usize> {
    hashes: [[u8; MAX_HASH_SIZE]; N],
    next: usize,
    duplicates: u32,
}

impl<const N: usize> SeenTable<N> {
    pub const fn new() -> Self {
        Self { hashes: [[0; MAX_HASH_SIZE]; N], next: 0, duplicates: 0 }
    }

    /// Whether `p` is in the table (counted as a duplicate when it is).
    pub fn was_seen(&mut self, p: &Packet) -> bool {
        let h = p.hash();
        let seen = self.hashes.contains(&h);
        if seen {
            self.duplicates = self.duplicates.saturating_add(1);
        }
        seen
    }

    pub fn mark_seen(&mut self, p: &Packet) {
        if N == 0 {
            return;
        }
        self.hashes[self.next] = p.hash();
        self.next = (self.next + 1) % N;
    }

    /// Forget `p` (an ACK that is expected again, `clear`).
    pub fn clear(&mut self, p: &Packet) {
        let h = p.hash();
        for e in self.hashes.iter_mut().filter(|e| **e == h) {
            *e = [0; MAX_HASH_SIZE];
        }
    }

    pub fn duplicates(&self) -> u32 {
        self.duplicates
    }
}

impl<const N: usize> Default for SeenTable<N> {
    fn default() -> Self {
        Self::new()
    }
}
