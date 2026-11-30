//! Segment map with work stealing: when a connection runs out of work it takes half of the largest remaining piece.

use serde::{Deserialize, Serialize};

const ALIGN: u64 = 64 * 1024;

/// Bytes `start..end` of the file; `pos` is the next byte to write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Segment {
    pub start: u64,
    pub end: u64,
    pub pos: u64,
}

impl Segment {
    pub fn remaining(&self) -> u64 {
        self.end - self.pos
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub size: u64,
    pub segs: Vec<Segment>,
    pub min_seg: u64,
}

impl Plan {
    /// Up to `conns` equal segments, none smaller than `min_seg` (one segment for small files).
    pub fn new(size: u64, conns: u16, min_seg: u64) -> Plan {
        let n = (size / min_seg.max(1)).min(size / ALIGN).clamp(1, conns.max(1) as u64);
        let step = (size / n) / ALIGN * ALIGN;
        let segs = (0..n)
            .map(|i| {
                let start = i * step;
                let end = if i + 1 == n { size } else { (i + 1) * step };
                Segment { start, end, pos: start }
            })
            .collect();
        Plan { size, segs, min_seg }
    }

    /// Split the segment with the most work left at its midpoint (64 KiB aligned).
    /// Returns the index of the new segment, or `None` if nothing has at least `2 * min_seg` left.
    pub fn steal(&mut self) -> Option<usize> {
        let (i, s) = self.segs.iter().enumerate().max_by_key(|(_, s)| s.remaining())?;
        if s.remaining() < 2 * self.min_seg {
            return None;
        }
        let ideal = s.pos + s.remaining() / 2;
        let mid = if ideal / ALIGN * ALIGN > s.pos { ideal / ALIGN * ALIGN } else { ideal };
        let end = s.end;
        self.segs[i].end = mid;
        self.segs.push(Segment { start: mid, end, pos: mid });
        Some(self.segs.len() - 1)
    }

    /// Index of the segment whose `start..end` holds byte `x`.
    pub fn seg_at(&self, x: u64) -> Option<usize> {
        self.segs.iter().position(|s| s.start <= x && x < s.end)
    }

    /// How many bytes from `x` on are already written without a gap (0 when byte `x` is missing).
    pub fn avail(&self, x: u64) -> u64 {
        let mut at = x;
        while let Some(i) = self.seg_at(at) {
            let s = self.segs[i];
            if at >= s.pos {
                break;
            }
            at = s.pos;
            if s.pos < s.end {
                break;
            }
        }
        at - x
    }

    /// Cut segment `i` at `at` (64 KiB aligned down, but past its write position): it keeps `pos..at`,
    /// a new free segment takes `at..end`. Returns the new index, or `None` when there is no room.
    pub fn split_at(&mut self, i: usize, at: u64) -> Option<usize> {
        let s = self.segs[i];
        let aligned = at / ALIGN * ALIGN;
        let at = if aligned > s.pos { aligned } else { at };
        if at <= s.pos || at >= s.end {
            return None;
        }
        self.segs[i].end = at;
        self.segs.push(Segment { start: at, end: s.end, pos: at });
        Some(self.segs.len() - 1)
    }

    pub fn done(&self) -> bool {
        self.segs.iter().all(|s| s.pos >= s.end)
    }

    pub fn remaining(&self) -> u64 {
        self.segs.iter().map(Segment::remaining).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const MIB: u64 = 1 << 20;

    fn covers(p: &Plan) -> bool {
        let mut s = p.segs.clone();
        s.sort_by_key(|x| x.start);
        s.first().map(|x| x.start) == Some(0)
            && s.last().map(|x| x.end) == Some(p.size)
            && s.windows(2).all(|w| w[0].end == w[1].start)
            && s.iter().all(|x| x.start <= x.pos && x.pos <= x.end)
    }

    #[test]
    fn new_splits_evenly() {
        let p = Plan::new(100 * MIB, 16, MIB);
        assert_eq!(p.segs.len(), 16);
        assert!(covers(&p));
        let lens: Vec<u64> = p.segs.iter().map(|s| s.end - s.start).collect();
        assert!(lens.iter().max().unwrap() - lens.iter().min().unwrap() <= 65536);
        assert_eq!(p.remaining(), 100 * MIB);
        assert!(!p.done());
    }

    #[test]
    fn small_file_fewer_segs() {
        assert_eq!(Plan::new(3 * MIB, 16, MIB).segs.len(), 3);
        assert_eq!(Plan::new(1000, 16, MIB).segs.len(), 1);
    }

    #[test]
    fn steal_splits_largest_midpoint() {
        let mut p = Plan::new(10 * MIB, 2, MIB); // two 5 MiB segments
        p.segs[0].pos = p.segs[0].start + MIB + 100; // seg 0 has ~4 MiB left, seg 1 has 5 MiB
        let i = p.steal().unwrap();
        assert_eq!(i, 2);
        let old = p.segs[1];
        let new = p.segs[2];
        assert_eq!(old.end, new.start);
        assert_eq!(new.pos, new.start);
        assert_eq!(new.end, 10 * MIB);
        assert_eq!(new.start % 65536, 0);
        let ideal = old.pos + (10 * MIB - old.pos) / 2;
        assert!(ideal.abs_diff(new.start) < 65536);
        assert!(covers(&p));
    }

    #[test]
    fn tiny_min_seg_never_overlaps() {
        let p = Plan::new(100_000, 8, 10_000);
        assert!(covers(&p));
        assert!(p.segs.iter().all(|s| s.end > s.start), "{:?}", p.segs);
    }

    #[test]
    fn steal_refuses_below_2x_min() {
        let mut p = Plan::new(MIB + MIB / 2, 1, MIB);
        assert_eq!(p.steal(), None);
    }

    #[test]
    fn done_when_all_positions_reach_end() {
        let mut p = Plan::new(4 * MIB, 4, MIB);
        for s in &mut p.segs {
            s.pos = s.end;
        }
        assert!(p.done());
        assert_eq!(p.remaining(), 0);
    }

    #[test]
    fn avail_follows_finished_segments() {
        let mut p = Plan::new(4 * MIB, 4, MIB); // four 1 MiB segments
        p.segs[0].pos = p.segs[0].end; // first fully written
        p.segs[1].pos = p.segs[1].start + 1000; // second partly
        assert_eq!(p.avail(0), MIB + 1000);
        assert_eq!(p.avail(MIB / 2), MIB / 2 + 1000);
        assert_eq!(p.avail(MIB + 1000), 0);
        assert_eq!(p.avail(3 * MIB), 0);
        for s in &mut p.segs {
            s.pos = s.end;
        }
        assert_eq!(p.avail(0), 4 * MIB);
        assert_eq!(p.avail(4 * MIB), 0);
    }

    #[test]
    fn split_at_keeps_coverage() {
        let mut p = Plan::new(8 * MIB, 1, MIB);
        p.segs[0].pos = 100;
        let j = p.split_at(0, 5 * MIB + 7).unwrap();
        assert_eq!(p.segs[0].end, 5 * MIB);
        assert_eq!(p.segs[j], Segment { start: 5 * MIB, end: 8 * MIB, pos: 5 * MIB });
        assert!(covers(&p));
        assert_eq!(p.split_at(0, 50), None, "before the write position");
        assert_eq!(p.split_at(j, 8 * MIB), None, "at the end");
    }

    #[test]
    fn coverage_invariant_after_many_steals() {
        let mut p = Plan::new(97 * MIB + 12345, 8, MIB);
        let mut x: u64 = 7;
        for _ in 0..500 {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let i = (x >> 33) as usize % p.segs.len();
            let s = &mut p.segs[i];
            s.pos = (s.pos + (x >> 40) % (3 * MIB)).min(s.end);
            let _ = p.steal();
            assert!(covers(&p));
        }
    }
}
