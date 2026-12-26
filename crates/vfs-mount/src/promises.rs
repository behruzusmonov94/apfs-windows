//! Space for data that Windows has accepted but not handed over yet.
//!
//! When a program appends to a file, Windows first only asks for a larger file.
//! The data stays in its cache and comes later, when it is too late to tell the
//! program that the disk is full. So the space must be set aside when the file
//! grows.

use std::collections::{BTreeMap, HashMap};

use vfs_core::FileId;

use crate::view::ALLOCATION_UNIT;

#[derive(Default)]
struct File {
    handles: usize,
    /// Parts that still have to be written, by start, with their ends.
    parts: BTreeMap<u64, u64>,
}

#[derive(Default)]
pub struct Promises {
    files: HashMap<FileId, File>,
    total: u64,
}

fn round_up(n: u64) -> u64 {
    n.checked_next_multiple_of(ALLOCATION_UNIT).unwrap_or(n)
}

impl Promises {
    /// Bytes set aside for all files.
    pub fn total(&self) -> u64 {
        self.total
    }

    pub fn opened(&mut self, id: FileId) {
        self.files.entry(id).or_default().handles += 1;
    }

    /// After the last one, Windows has nothing left to write.
    pub fn closed(&mut self, id: FileId) {
        let Some(file) = self.files.get_mut(&id) else { return };
        file.handles -= 1;
        if file.handles == 0 {
            self.total -= file.parts.iter().map(|(start, end)| end - start).sum::<u64>();
            self.files.remove(&id);
        }
    }

    /// Bytes that growing a file from `old` to `new` takes.
    pub fn needed(old: u64, new: u64) -> u64 {
        round_up(new).saturating_sub(round_up(old))
    }

    /// The file now has another size.
    pub fn resized(&mut self, id: FileId, old: u64, new: u64) {
        let (old, new) = (round_up(old), round_up(new));
        if new < old {
            self.take(id, new, u64::MAX);
        } else if let Some(file) = self.files.get_mut(&id).filter(|_| new > old) {
            // Appending in small steps must not make a long list.
            let last = file.parts.last_entry().filter(|e| *e.get() == old);
            match last {
                Some(mut e) => drop(e.insert(new)),
                None => drop(file.parts.insert(old, new)),
            }
            self.total += new - old;
        }
    }

    /// Data has arrived, so its space is no longer only promised.
    pub fn written(&mut self, id: FileId, offset: u64, len: u64) {
        self.take(id, offset / ALLOCATION_UNIT * ALLOCATION_UNIT, round_up(offset.saturating_add(len)));
    }

    /// Bytes of this range that nothing was set aside for.
    pub fn uncovered(&self, id: FileId, offset: u64, len: u64) -> u64 {
        let (from, to) = (offset / ALLOCATION_UNIT * ALLOCATION_UNIT, round_up(offset.saturating_add(len)));
        let parts = self.files.get(&id).into_iter().flat_map(|f| f.parts.range(..to));
        let covered: u64 = parts.map(|(&start, &end)| end.min(to).saturating_sub(start.max(from))).sum();
        to - from - covered
    }

    fn take(&mut self, id: FileId, from: u64, to: u64) {
        let Some(file) = self.files.get_mut(&id) else { return };
        while let Some((&start, &end)) = file.parts.range(..to).next_back().filter(|(_, &end)| end > from) {
            file.parts.remove(&start);
            if end > to {
                file.parts.insert(to, end);
            }
            if start < from {
                file.parts.insert(start, from);
            }
            self.total -= end.min(to) - start.max(from);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const K: u64 = 4096;

    #[test]
    fn follows_a_cached_file() {
        let mut p = Promises::default();
        p.opened(1);
        p.opened(1);
        p.resized(1, 0, 10);
        p.resized(1, 10, 5 * K);
        p.resized(1, 5 * K, 10 * K);
        assert_eq!((p.total(), p.files[&1].parts.len()), (10 * K, 1));
        // Twice the same part, as when a page changes again.
        for _ in 0..2 {
            p.written(1, 2 * K, K + 1);
            assert_eq!(p.total(), 8 * K);
        }
        assert_eq!(p.uncovered(1, K, 4 * K), 2 * K);
        assert_eq!(p.uncovered(2, 5, 1), K);
        p.resized(1, 10 * K, 6 * K - 5);
        assert_eq!(p.total(), 4 * K);
        p.written(1, 0, 5);
        p.closed(1);
        assert_eq!(p.total(), 3 * K);
        p.closed(1);
        assert_eq!((p.total(), p.files.len()), (0, 0));
    }

    /// Against a list of single blocks.
    #[test]
    fn random_ranges() {
        let mut seed = 1u64;
        let mut below = |n: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (seed >> 33) % n
        };
        let (mut p, mut blocks, mut size) = (Promises::default(), vec![false; 64], 0u64);
        p.opened(1);
        for _ in 0..20_000 {
            let (at, len) = (below(64 * K), below(20 * K) + 1);
            if below(3) == 0 {
                p.resized(1, size, at);
                for (i, b) in blocks.iter_mut().enumerate() {
                    let i = i as u64 * K;
                    *b = i < round_up(at) && (*b || i >= round_up(size));
                }
                size = at;
            } else {
                let range = (at / K) as usize..(((at + len).div_ceil(K)) as usize);
                let missing = range.clone().filter(|&i| !blocks.get(i).copied().unwrap_or(false)).count();
                assert_eq!(p.uncovered(1, at, len), missing as u64 * K);
                p.written(1, at, len);
                blocks.iter_mut().take(range.end).skip(range.start).for_each(|b| *b = false);
            }
            assert_eq!(p.total(), blocks.iter().filter(|&&b| b).count() as u64 * K);
        }
    }
}
