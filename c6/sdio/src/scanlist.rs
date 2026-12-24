//! The order of a scan's networks (#871), strongest first.
//!
//! Not the library's sort: above 20 entries it takes 4 KiB of stack for itself. The radio thread has 8 KiB and its own frame
//! is about half of that, so the first scan in a busy place would have run into the guard. Here only indices move, in place.
use lichen_link::wifi::SCAN_MAX_APS;

/// The strongest `SCAN_MAX_APS` networks of a scan, as indices into the driver's list.
pub struct Strongest {
    /// (level in dBm, index), strongest first; equals in the order the driver gave them.
    at: [(i8, u8); SCAN_MAX_APS],
    n: usize,
}

impl Strongest {
    /// `levels`: one per network, in the driver's order. Of more than 256 the first 256 count (the driver is asked for
    /// `SCAN_MAX_APS`).
    pub fn of(levels: impl Iterator<Item = i8>) -> Strongest {
        let mut s = Strongest { at: [(0, 0); SCAN_MAX_APS], n: 0 };
        for (i, level) in (0..=u8::MAX).zip(levels) {
            let ahead = s.at.iter().take(s.n).take_while(|e| e.0 >= level).count();
            let behind = s.at.get_mut(ahead..).unwrap_or(&mut []);
            if behind.is_empty() {
                continue; // full, and weaker than all of them
            }
            behind.rotate_right(1); // a free place, or the weakest one, comes to the front
            if let Some(e) = behind.first_mut() {
                *e = (level, i);
            }
            s.n = s.n.saturating_add(1).min(SCAN_MAX_APS);
        }
        s
    }

    pub fn indices(&self) -> impl Iterator<Item = usize> + '_ {
        self.at.iter().take(self.n).map(|e| usize::from(e.1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    fn order(levels: &[i8]) -> Vec<usize> {
        Strongest::of(levels.iter().copied()).indices().collect()
    }

    #[test]
    fn strongest_first_and_equals_as_they_came() {
        assert_eq!(order(&[]), []);
        assert_eq!(order(&[-74]), [0]);
        assert_eq!(order(&[-80, -40, -80, -60, -40]), [1, 4, 3, 0, 2]);
        assert_eq!(order(&[i8::MIN, i8::MAX, 0]), [1, 2, 0]);
    }

    /// Any number of networks, against the library's stable sort.
    #[test]
    fn a_long_list_keeps_the_strongest() {
        let mut x = 7u32;
        for n in [19, 20, 21, 35, 36, 37, 60, 255, 256] {
            let levels: Vec<i8> = (0..n)
                .map(|_| {
                    x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    -30 - ((x >> 16) % 70) as i8
                })
                .collect();
            let mut want: Vec<usize> = (0..levels.len()).collect();
            want.sort_by_key(|&i| core::cmp::Reverse(levels[i]));
            want.truncate(SCAN_MAX_APS);
            assert_eq!(order(&levels), want, "{n} networks");
        }
    }
}
