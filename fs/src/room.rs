//! The free room of the system volume (#981), without a walk through it after every change.
//!
//! LittleFS keeps no count of its free blocks. The engine counts them from its directories, one step at a time
//! (`littlefs::BlockCount`), and says how many blocks it has handed out. So between two counts the room is what the last
//! one found, less everything handed out since. That is never too much: a block in use now was either in use when the
//! count began, or was handed out after that. What was in use but may have escaped the count, because names or open files
//! changed while it ran, is added to what it found (`finish`). What is given back shows at the next count, which starts
//! once enough has changed to matter.
//!
//! Too little would refuse somebody who has room. So with less room than an app can ask for at once (`TELL`) only a count
//! that nothing has changed since is told, and asking for another one starts it.

use lichen_abi::manifest::SD_HEAP_MAX;
use littlefs::BlockCount;

/// Blocks (1 MiB) that may change hands before a new count, on a volume with room; on a nearly full one a quarter of what
/// is left.
pub(crate) const DRIFT: u32 = 256;
/// The least of it: a full volume is not counted again after every single change.
const DRIFT_MIN: u32 = 8;
/// Blocks: what a program saves in one go is in its memory first, so with this much free nobody is refused, and the number
/// may be a little low.
pub(crate) const TELL: u32 = SD_HEAP_MAX / 4096 + DRIFT;
/// What a change of names may give back, where nobody looks how much it is.
pub(crate) const NAMES: u32 = 2;

#[derive(Clone, Copy)]
struct Running {
    count: BlockCount,
    /// What the engine had handed out when it began.
    mark: u32,
    /// Blocks of files whose entries moved or were published meanwhile: the count may have missed them, or not.
    moved: u32,
    /// Files were published, closed, moved or removed meanwhile, and gave back this much as far as known.
    events: Option<u32>,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Room {
    /// The blocks in use that the last whole count found at most, and what the engine had handed out when it began.
    counted: Option<(u32, u32)>,
    running: Option<Running>,
    /// Blocks given back since, or counted twice, as far as known: a reason to count again, never room.
    given: u32,
    /// Blocks that only open files held at the last count: they are given back or change hands when those close.
    held: u32,
    /// Somebody asked and got no answer: count again however little has changed.
    asked: bool,
    /// The last count hit an error: the next one waits for a change.
    failed: bool,
}

impl Room {
    /// Free blocks out of `total`, `None` before the first count is through. `taken`: what the engine has handed out.
    pub fn free(&self, total: u32, taken: u32) -> Option<u32> {
        let (used, mark) = self.counted?;
        Some(total.saturating_sub(used).saturating_sub(taken.wrapping_sub(mark)))
    }

    /// Blocks by which `free` may be too low.
    fn drift(&self, taken: u32) -> u32 {
        self.counted.map_or(0, |(_, mark)| taken.wrapping_sub(mark)).saturating_add(self.given)
    }

    /// `free` for somebody who may be refused by it: `None` while it is low and not certain.
    pub fn tell(&mut self, total: u32, taken: u32) -> Option<u32> {
        let free = self.free(total, taken)?;
        let drift = self.drift(taken);
        if free >= TELL || (drift == 0 && self.held == 0) {
            return Some(free);
        }
        // a file that is open and changed counts twice until it is synced: counting again would not help
        self.asked |= drift > 0;
        None
    }

    /// Whether an idle moment has a step of a count to do.
    pub fn due(&self, total: u32, taken: u32) -> bool {
        let Some(free) = self.free(total, taken) else { return !self.failed };
        let enough = self.asked || self.drift(taken) >= (free / 4).clamp(DRIFT_MIN, DRIFT);
        !self.failed && (self.running.is_some() || enough)
    }

    /// The count under way.
    pub fn running(&self) -> Option<BlockCount> {
        self.running.map(|r| r.count)
    }

    pub fn start(&mut self, count: BlockCount, taken: u32) {
        self.running = Some(Running { count, mark: taken, moved: 0, events: None });
    }

    /// The count under way after a step.
    pub fn stepped(&mut self, count: BlockCount) {
        if let Some(r) = &mut self.running {
            r.count = count;
        }
    }

    /// The count under way is through, and open files hold `held` blocks now.
    ///
    /// Without events its numbers stand. With them, a file that was open at the start may be published now and counted by
    /// its entry too, and one that is open now may hold what no entry names any more: all of it is added. That is a reason
    /// to count again, and so is what was given back after the count had passed it.
    pub fn finish(&mut self, held: u32) {
        let Some(Running { count, mark, moved, events }) = self.running.take() else { return };
        let more = if events.is_some() { moved.saturating_add(held) } else { 0 };
        self.counted = Some((count.entries.saturating_add(count.held).saturating_add(more), mark));
        self.given = events.map_or(0, |given| given.saturating_add(more).saturating_add(count.held).max(1));
        self.held = if events.is_some() { held } else { count.held };
        self.asked = false;
    }

    pub fn step_failed(&mut self) {
        (self.running, self.failed) = (None, true);
    }

    /// The device failed in a change: what the engine knows and what is on the card may differ, so a count under way ends.
    pub fn change_failed(&mut self) {
        self.running = None;
    }

    /// Data was written: only blocks handed out since can have come to a file.
    pub fn written(&mut self) {
        self.failed = false;
    }

    /// Entries came, went or moved, and may give back `given` blocks. `moved`: the blocks of the one that has another place
    /// now.
    pub fn renamed(&mut self, given: u32, moved: u32) {
        self.failed = false;
        self.given = self.given.saturating_add(given);
        if let Some(r) = &mut self.running {
            r.events = Some(r.events.unwrap_or(0).saturating_add(given));
            r.moved = r.moved.saturating_add(moved);
        }
    }

    /// Before open files that hold `now` blocks are synced or closed. A count under way may have passed their entries and
    /// not seen those blocks, and nothing hands them out again: a file whose entry another handle has changed meanwhile
    /// gets back the data it had.
    pub fn published(&mut self, now: u32) {
        let held = core::mem::take(&mut self.held);
        self.renamed(held, now);
    }
}
