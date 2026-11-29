//! Coverage as an exploration signal: AFL's hit-count buckets over the
//! nodes' counter maps (see [`rewind_vmm::coverage`]), and a virgin map of
//! the (node, slot, bucket) features no run has reached yet.
//!
//! A run's counters are cumulative from boot, so a branch's features include
//! its parent's prefix; what tells two runs apart is which buckets each sets,
//! and a run is novel when it sets one the whole exploration has not seen,
//! on any worker.

use std::collections::BTreeMap;

use rewind_vmm::coverage::{Coverage, MAP_LEN, probe_slot};
use serde::{Deserialize, Serialize};

/// AFL's buckets of a hit count, one bit each: 1, 2, 3, 4-7, 8-15, 16-31,
/// 32-127 and 128 or more. A count of 0 sets none.
pub const fn bucket(count: u8) -> u8 {
    match count {
        0 => 0,
        1 => 1 << 0,
        2 => 1 << 1,
        3 => 1 << 2,
        4..=7 => 1 << 3,
        8..=15 => 1 << 4,
        16..=31 => 1 << 5,
        32..=127 => 1 << 6,
        128..=255 => 1 << 7,
    }
}

/// One feature: a node's slot reached in one bucket.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Feature {
    pub node: u16,
    pub slot: u16,
    /// The bucket's bit (see [`bucket`]).
    pub bucket: u8,
}

/// The features a node's counter map sets, in slot order.
pub fn features(node: usize, map: &[u8]) -> Vec<Feature> {
    map.iter()
        .enumerate()
        .filter(|(_, c)| **c != 0)
        .map(|(slot, &c)| Feature {
            node: node as u16,
            slot: slot as u16,
            bucket: bucket(c),
        })
        .collect()
}

/// The features every node's coverage sets.
pub fn cluster_features(coverage: &[Option<Coverage>]) -> Vec<Feature> {
    coverage
        .iter()
        .enumerate()
        .filter_map(|(node, c)| c.as_ref().map(|c| features(node, &c.map)))
        .flatten()
        .collect()
}

/// What a run reached first: features no run had set, and among them the
/// (node, slot) pairs no run had reached in any bucket.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Novelty {
    pub features: Vec<Feature>,
    pub slots: Vec<(u16, u16)>,
}

impl Novelty {
    pub fn is_empty(&self) -> bool {
        self.features.is_empty()
    }
}

/// The (node, slot, bucket) features some run has reached, over a whole
/// exploration: AFL's virgin map, kept the other way around.
#[derive(Clone, Debug, Default)]
pub struct Virgin {
    /// Per node, the bucket bits seen in each slot.
    seen: Vec<Vec<u8>>,
    features: usize,
    slots: usize,
}

impl Virgin {
    /// Notes `features` as seen and returns the ones that were not: what
    /// makes the run that set them novel.
    pub fn add(&mut self, features: &[Feature]) -> Novelty {
        let mut novelty = Novelty::default();
        for f in features {
            let node = f.node as usize;
            if self.seen.len() <= node {
                self.seen.resize_with(node + 1, || vec![0; MAP_LEN]);
            }
            let cell = &mut self.seen[node][f.slot as usize];
            if *cell & f.bucket == 0 {
                if *cell == 0 {
                    self.slots += 1;
                    novelty.slots.push((f.node, f.slot));
                }
                *cell |= f.bucket;
                self.features += 1;
                novelty.features.push(*f);
            }
        }
        novelty
    }

    /// Whether any of `features` is unseen, without noting them.
    pub fn has_new(&self, features: &[Feature]) -> bool {
        features.iter().any(|f| {
            self.seen
                .get(f.node as usize)
                .is_none_or(|n| n[f.slot as usize] & f.bucket == 0)
        })
    }

    /// (node, slot, bucket) features seen.
    pub fn features(&self) -> usize {
        self.features
    }

    /// (node, slot) pairs seen in any bucket.
    pub fn slots(&self) -> usize {
        self.slots
    }
}

/// What a slot stands for: the probes whose names hash into it, or, with
/// none, an edge (or a probe of a name the host never saw).
pub fn slot_names(names: &BTreeMap<u64, String>) -> BTreeMap<u16, Vec<String>> {
    let mut by_slot: BTreeMap<u16, Vec<String>> = BTreeMap::new();
    for (hash, name) in names {
        by_slot
            .entry(probe_slot(*hash) as u16)
            .or_default()
            .push(name.clone());
    }
    by_slot
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_are_afls() {
        let got: Vec<u8> = [0u8, 1, 2, 3, 4, 7, 8, 15, 16, 31, 32, 127, 128, 255]
            .iter()
            .map(|&c| bucket(c))
            .collect();
        assert_eq!(got, [0, 1, 2, 4, 8, 8, 16, 16, 32, 32, 64, 64, 128, 128]);
    }

    fn f(node: u16, slot: u16, count: u8) -> Feature {
        Feature {
            node,
            slot,
            bucket: bucket(count),
        }
    }

    /// A run is novel for a slot it reaches first, and for a bucket of a
    /// slot it reaches more or less often than any run before; the same
    /// slot on another node is another feature.
    #[test]
    fn novelty_is_a_new_slot_or_bucket() {
        let mut v = Virgin::default();
        let first = v.add(&[f(0, 5, 1), f(0, 9, 3)]);
        assert_eq!(first.features, [f(0, 5, 1), f(0, 9, 3)]);
        assert_eq!(first.slots, [(0, 5), (0, 9)]);
        assert!(!v.has_new(&[f(0, 5, 1)]));
        assert!(v.add(&[f(0, 5, 1), f(0, 9, 3)]).is_empty());
        let more = v.add(&[f(0, 5, 6)]);
        assert_eq!(more.features, [f(0, 5, 6)]);
        assert_eq!(more.slots, []);
        assert!(v.add(&[f(0, 5, 5)]).is_empty());
        assert!(v.has_new(&[f(1, 5, 1)]));
        assert_eq!(v.add(&[f(1, 5, 1)]).slots, [(1, 5)]);
        assert_eq!((v.features(), v.slots()), (4, 3));
    }

    #[test]
    fn features_skip_zero_counters() {
        let mut map = vec![0u8; MAP_LEN];
        map[3] = 200;
        map[MAP_LEN - 1] = 2;
        assert_eq!(
            features(1, &map),
            [f(1, 3, 200), f(1, (MAP_LEN - 1) as u16, 2)]
        );
    }
}
