//! As much of a folder as the screen needs (#980): the entries around one place, in the order they are shown, found in one
//! pass over the folder whatever its length, with the number of those before them and of all.
use core::cmp::Ordering;
use core::fmt::Write;
use lichen_home::home::Line;

/// Rows a screen shows at most.
pub const ROWS: usize = 9;
/// How many entries are kept before the place the folder is read around, when there are enough on both sides: two pages
/// either way, and the rows around the focus there, wherever on the screen it is.
pub const BEFORE: usize = 3 * ROWS;
/// Entries kept at most.
pub const KEPT: usize = 2 * BEFORE;
/// The longest name: the service's own limit.
pub const NAME: usize = lichen_sdk::abi::svc::fs::NAME_MAX;
/// Entries one folder shows at most: a list numbers its rows in 16 bits.
pub const MOST: usize = u16::MAX as usize - 1;

#[derive(Clone, Copy)]
pub struct Item {
    name: [u8; NAME],
    len: u8,
    /// The real name is longer than `NAME`: the service does not find the entry by what is left of it.
    pub cut: bool,
    pub dir: bool,
    pub size: u64,
}

impl Item {
    pub fn new(name: &str, dir: bool, size: u64) -> Self {
        let kept = lichen_sdk::system::clip(name, NAME);
        let mut buf = [0; NAME];
        buf[..kept.len()].copy_from_slice(kept.as_bytes());
        Item { name: buf, len: kept.len() as u8, cut: kept.len() < name.len(), dir, size }
    }
    pub fn name(&self) -> &str {
        core::str::from_utf8(self.buf()).unwrap_or("")
    }
    fn buf(&self) -> &[u8] {
        &self.name[..self.len as usize]
    }

    /// Folders before files, then names without a look at capitals, then names as they are.
    fn by_name(&self, other: &Item) -> Ordering {
        fn fold(i: &Item) -> impl Iterator<Item = u8> + '_ {
            i.buf().iter().map(u8::to_ascii_lowercase)
        }
        other.dir.cmp(&self.dir).then_with(|| fold(self).cmp(fold(other))).then_with(|| self.buf().cmp(other.buf()))
    }

    /// The order of the list. Two entries have the same name only when both were cut: the smaller one comes first then.
    fn order(&self, other: &Item) -> Ordering {
        self.by_name(other).then_with(|| self.size.cmp(&other.size))
    }

    /// `sum` with this entry in it (FNV-1a): two readings of a folder that nobody changed end with the same number.
    pub fn mix(&self, sum: u32) -> u32 {
        let rest = [self.len, self.dir as u8 | (self.cut as u8) << 1];
        let bytes = self.buf().iter().chain(&rest).copied().chain(self.size.to_le_bytes());
        bytes.fold(sum, |h, b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193))
    }
}

/// `name` in at most `most` characters: whole, or its beginning and its end with three dots between them, so that long
/// names which differ in their last characters stay two names (docs/ui-standard.md R2).
pub fn fit(name: &str, most: usize) -> Line {
    let mut l = Line::new();
    let n = name.chars().count();
    if n <= most {
        let _ = l.write_str(name);
        return l;
    }
    let tail = most.saturating_sub(3) / 3;
    for c in name.chars().take(most.saturating_sub(3 + tail)) {
        let _ = l.write_char(c);
    }
    let _ = l.write_str("...");
    for c in name.chars().skip(n - tail) {
        let _ = l.write_char(c);
    }
    l
}

/// Where in a folder: what the kept entries lie around.
#[derive(Clone, Copy)]
pub enum Place {
    First,
    /// The first entry that does not come before this one: itself, or what follows where it was.
    At(Item),
    Last,
}

/// The kept entries of one folder, in order.
pub struct Listing {
    items: [Item; KEPT],
    n: usize,
    around: Place,
    /// Of the kept entries those before `around`, of all entries those before it, and all.
    before: usize,
    lead: usize,
    total: usize,
}

impl Listing {
    pub const fn new() -> Self {
        const NONE: Item = Item { name: [0; NAME], len: 0, cut: false, dir: false, size: 0 };
        Listing { items: [NONE; KEPT], n: 0, around: Place::First, before: 0, lead: 0, total: 0 }
    }

    /// Empty, for a pass over the folder that keeps what lies around `around`.
    pub fn begin(&mut self, around: Place) {
        self.around = around;
        (self.n, self.before, self.lead, self.total) = (0, 0, 0, 0);
    }

    /// The pass's next entry, in whatever order the card gives them.
    ///
    /// When one is too many, the side of `around` that has more than its share loses its farthest: the front while more than
    /// `BEFORE` are there, else the end. Neither is needed later. The front keeps `BEFORE`, or as many more as the end
    /// leaves free, and the end only grows.
    pub fn push(&mut self, item: Item) {
        let early = match &self.around {
            Place::First => false,
            Place::At(key) => item.by_name(key).is_lt(),
            Place::Last => true,
        };
        self.total += 1;
        self.lead += usize::from(early);
        let at = self.items[..self.n].partition_point(|i| i.order(&item).is_le());
        let before = self.before + usize::from(early);
        if self.n < KEPT {
            self.items.copy_within(at..self.n, at + 1);
            self.items[at] = item;
            self.n += 1;
            self.before = before;
        } else if before > BEFORE {
            // the first one goes, and that is an early one
            if at > 0 {
                self.items.copy_within(1..at, 0);
                self.items[at - 1] = item;
                self.before = before - 1;
            }
        } else if at < KEPT {
            self.items.copy_within(at..KEPT - 1, at + 1);
            self.items[at] = item;
            self.before = before;
        }
    }

    /// Entries in the folder, kept or not.
    pub fn len(&self) -> usize {
        self.total
    }
    pub fn is_empty(&self) -> bool {
        self.total == 0
    }
    /// The kept entries by their number in the folder.
    pub fn kept(&self) -> core::ops::Range<usize> {
        let first = self.lead - self.before;
        first..first + self.n
    }
    /// The entry with number `i` in the folder; None when it is not one of the kept ones.
    pub fn get(&self, i: usize) -> Option<&Item> {
        self.items[..self.n].get(i.checked_sub(self.kept().start)?)
    }
    pub fn around(&self) -> Place {
        self.around
    }
    /// The number of the entry at `around`: how many come before it.
    pub fn lead(&self) -> usize {
        self.lead
    }

    /// Entry `i` as a place, with its distance to the first entry that is the same place (more than 0 only when several
    /// names were cut to the same one).
    pub fn place(&self, i: usize) -> Option<(Place, usize)> {
        let item = *self.get(i)?;
        let same = |j: &usize| self.get(*j).is_some_and(|o| o.by_name(&item).is_eq());
        Some((Place::At(item), (self.kept().start..i).rev().take_while(same).count()))
    }
}

impl Default for Listing {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::format;
    use std::string::String;
    use std::vec::Vec;

    /// Small numbers from a fixed seed.
    struct Dice(u32);
    impl Dice {
        fn roll(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 17;
            self.0 ^= self.0 << 5;
            self.0 as usize % n
        }
    }

    fn folder(d: &mut Dice, n: usize) -> Vec<Item> {
        let mut out: Vec<Item> = Vec::new();
        while out.len() < n {
            let name: String = format!("{}{}", ["a", "A", "b", "Zz", "_"][d.roll(5)], d.roll(4 * n));
            if !out.iter().any(|i| i.name() == name) {
                out.push(Item::new(&name, d.roll(4) == 0, d.roll(9) as u64));
            }
        }
        out
    }

    fn names<'a>(items: impl Iterator<Item = &'a Item>) -> Vec<(bool, String)> {
        items.map(|i| (i.dir, i.name().into())).collect()
    }

    /// Whatever the folder, its order on the card and the place: what is kept is a piece of the sorted folder without a gap,
    /// with half of it on each side of the place or everything that is there.
    #[test]
    fn the_kept_entries_are_those_around_the_place() {
        let mut d = Dice(0x1234_5678);
        let mut list = Listing::new();
        for round in 0..3000 {
            let n = [0, 1, 7, KEPT - 1, KEPT, KEPT + 1, 3 * KEPT][round % 7];
            let items = folder(&mut d, n);
            let mut sorted = items.clone();
            sorted.sort_by(|a, b| a.order(b));
            let around = match d.roll(8) {
                0 => Place::First,
                1 => Place::Last,
                2 | 3 if n > 0 => Place::At(items[d.roll(n)]),
                // often not in the folder
                _ => Place::At(folder(&mut d, 1)[0]),
            };
            list.begin(around);
            for i in &items {
                list.push(*i);
            }
            let lead = match around {
                Place::First => 0,
                Place::At(k) => sorted.iter().filter(|i| i.by_name(&k).is_lt()).count(),
                Place::Last => n,
            };
            let start = lead.saturating_sub(BEFORE).min(n.saturating_sub(KEPT));
            assert_eq!((list.len(), list.lead(), list.kept()), (n, lead, start..n.min(start + KEPT)), "round {round}");
            assert_eq!(names(list.kept().map(|i| list.get(i).unwrap())), names(sorted[list.kept()].iter()));
            assert!(list.get(list.kept().end).is_none() && start.checked_sub(1).is_none_or(|i| list.get(i).is_none()));
        }
    }

    #[test]
    fn folders_come_first_and_capitals_do_not_count() {
        let mut list = Listing::new();
        for (name, dir) in [("b.txt", false), ("Zoo", true), ("a.txt", false), ("B.txt", false), ("archive", true)] {
            list.push(Item::new(name, dir, 0));
        }
        let got: Vec<&str> = (0..5).map(|i| list.get(i).unwrap().name()).collect();
        assert_eq!(got, ["archive", "Zoo", "a.txt", "B.txt", "b.txt"]);
    }

    #[test]
    fn a_name_the_service_cut_is_marked_and_two_of_them_are_two_entries() {
        let long = "n".repeat(NAME + 1);
        assert!(Item::new(&long, false, 1).cut && !Item::new(&long[..NAME], false, 1).cut);
        let mut list = Listing::new();
        for size in [30, 10, 20] {
            list.push(Item::new(&long, false, size));
        }
        list.push(Item::new("a", false, 0));
        assert_eq!((1..4).map(|i| list.get(i).unwrap().size).collect::<Vec<_>>(), [10, 20, 30]);
        assert_eq!((0..4).map(|i| list.place(i).unwrap().1).collect::<Vec<_>>(), [0, 0, 1, 2]);
    }

    #[test]
    fn the_sum_sees_every_part_of_an_entry() {
        let base = Item::new("name", false, 5);
        let others = [
            Item::new("nam", false, 5),
            Item::new("name", true, 5),
            Item::new("name", false, 6),
            Item { cut: true, ..base },
        ];
        assert!(others.iter().all(|o| o.mix(7) != base.mix(7)) && base.mix(7) == base.mix(7));
    }

    #[test]
    fn a_long_name_keeps_its_beginning_and_its_end() {
        assert_eq!(fit("holiday-in-norway-0123.jpg", 26).as_str(), "holiday-in-norway-0123.jpg");
        assert_eq!(fit("holiday-in-norway-0123.jpg", 20).as_str(), "holiday-in-n...3.jpg");
        assert_eq!(fit("holiday-in-norway-0123.jpg", 2).as_str(), "...");
        assert_eq!(fit("éééééééééé", 6).as_str(), "éé...é");
    }
}
