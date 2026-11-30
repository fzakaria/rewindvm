//! A replica's log: the entries after the index its snapshot holds the
//! state at (its base). Index 0 is the empty state of term 0.

use crate::msg::Entry;

#[derive(Debug, Default)]
pub struct Log {
    base: u64,
    base_term: u64,
    entries: Vec<Entry>,
}

impl Log {
    /// The index the snapshot below the entries holds the state at.
    pub fn base(&self) -> u64 {
        self.base
    }

    pub fn last_index(&self) -> u64 {
        self.base + self.entries.len() as u64
    }

    pub fn last_term(&self) -> u64 {
        self.term_at(self.last_index())
            .expect("the last index is always held")
    }

    /// The term of the entry at `index`, or of the snapshot at the base;
    /// None for an index before the base or past the end.
    pub fn term_at(&self, index: u64) -> Option<u64> {
        if index == self.base {
            Some(self.base_term)
        } else if index > self.base && index <= self.last_index() {
            Some(self.entries[(index - self.base - 1) as usize].term)
        } else {
            None
        }
    }

    /// The entry at `index`, which must be after the base and held.
    pub fn entry(&self, index: u64) -> &Entry {
        assert!(
            index > self.base && index <= self.last_index(),
            "entry {index} is not in the log ({}, {}]",
            self.base,
            self.last_index()
        );
        &self.entries[(index - self.base - 1) as usize]
    }

    pub fn push(&mut self, e: Entry) {
        self.entries.push(e);
    }

    /// Drops the entries after `index`, which is at the base or after it.
    pub fn truncate_after(&mut self, index: u64) {
        assert!(index >= self.base, "truncating before the base");
        self.entries.truncate((index - self.base) as usize);
    }

    /// The entries in `(from, to]`; `from` at the base or after it.
    pub fn slice(&self, from: u64, to: u64) -> Vec<Entry> {
        let to = to.min(self.last_index());
        if to <= from {
            return Vec::new();
        }
        self.entries[(from - self.base) as usize..(to - self.base) as usize].to_vec()
    }

    /// Drops the entries up to `index`, which a snapshot now holds the
    /// state at.
    pub fn compact_to(&mut self, index: u64) {
        let term = self.term_at(index).expect("compacting to an index held");
        self.entries.drain(..(index - self.base) as usize);
        self.base = index;
        self.base_term = term;
    }

    /// Makes a snapshot at `index` of `term` the base: the entries after it
    /// stay if the log holds that very entry (they follow the snapshot's
    /// history), and all go otherwise. Returns whether any stayed.
    pub fn reset_to_snapshot(&mut self, index: u64, term: u64) -> bool {
        if index > self.base && self.term_at(index) == Some(term) {
            self.compact_to(index);
            !self.entries.is_empty()
        } else {
            self.entries.clear();
            self.base = index;
            self.base_term = term;
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::msg::Cmd;

    fn log(terms: &[u64]) -> Log {
        let mut l = Log::default();
        for &term in terms {
            l.push(Entry {
                term,
                cmd: Cmd::Noop,
            });
        }
        l
    }

    #[test]
    fn indexes_count_from_the_base() {
        let mut l = log(&[1, 1, 2, 2, 3]);
        assert_eq!((l.base(), l.last_index(), l.last_term()), (0, 5, 3));
        l.compact_to(2);
        assert_eq!((l.base(), l.last_index()), (2, 5));
        assert_eq!(l.term_at(1), None);
        assert_eq!(l.term_at(2), Some(1));
        assert_eq!(l.term_at(3), Some(2));
        assert_eq!(l.term_at(6), None);
        assert_eq!(l.entry(5).term, 3);
        assert_eq!(
            l.slice(2, 4).iter().map(|e| e.term).collect::<Vec<_>>(),
            [2, 2]
        );
        assert_eq!(l.slice(4, 99).len(), 1);
        l.truncate_after(3);
        assert_eq!((l.last_index(), l.last_term()), (3, 2));
    }

    /// A snapshot whose last entry the log holds keeps what follows it;
    /// one of another history replaces the log.
    #[test]
    fn a_snapshot_keeps_the_entries_that_follow_it() {
        let mut l = log(&[1, 1, 2, 2]);
        assert!(l.reset_to_snapshot(2, 1));
        assert_eq!((l.base(), l.last_index()), (2, 4));
        let mut l = log(&[1, 1, 2, 2]);
        assert!(!l.reset_to_snapshot(3, 3));
        assert_eq!((l.base(), l.last_index(), l.last_term()), (3, 3, 3));
        let mut l = log(&[1]);
        assert!(!l.reset_to_snapshot(9, 4));
        assert_eq!((l.base(), l.last_index(), l.last_term()), (9, 9, 4));
    }
}
