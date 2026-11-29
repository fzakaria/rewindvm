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

/// The sites a program's C and Rust SDK calls name, read offline from its
/// ELF's `rewind_sites` section: each record a kind byte
/// ([`rewind_vmm::coverage::KIND_PROBE`] or `KIND_BUGGIFY`), the name, and a
/// NUL. Every site the program has is there, the ones no run reached
/// included; a program without SDK sites has none.
pub fn sites_in_elf(elf: &[u8]) -> anyhow::Result<Vec<(u8, String)>> {
    use anyhow::{Context, bail};
    // The bytes at `off` for `len`, or an error where the file says to look
    // past its end (or past the address space, in a corrupt file).
    let span = |off: usize, len: usize| -> anyhow::Result<&[u8]> {
        off.checked_add(len)
            .and_then(|end| elf.get(off..end))
            .context("the ELF names bytes past its end")
    };
    let u16_at =
        |off: usize| -> anyhow::Result<u16> { Ok(u16::from_le_bytes(span(off, 2)?.try_into()?)) };
    let u32_at =
        |off: usize| -> anyhow::Result<u32> { Ok(u32::from_le_bytes(span(off, 4)?.try_into()?)) };
    let u64_at =
        |off: usize| -> anyhow::Result<u64> { Ok(u64::from_le_bytes(span(off, 8)?.try_into()?)) };
    if elf.get(..6) != Some(&[0x7f, b'E', b'L', b'F', 2, 1][..]) {
        bail!("not a little-endian 64-bit ELF");
    }
    let shoff = u64_at(0x28)? as usize;
    let shentsize = u16_at(0x3a)? as usize;
    let shnum = u16_at(0x3c)? as usize;
    let shstrndx = u16_at(0x3e)? as usize;
    let section = |i: usize| -> anyhow::Result<(u32, usize, usize)> {
        let at = i
            .checked_mul(shentsize)
            .and_then(|o| o.checked_add(shoff))
            .context("the ELF's section headers overflow")?;
        Ok((
            u32_at(at)?,
            u64_at(at + 0x18)? as usize,
            u64_at(at + 0x20)? as usize,
        ))
    };
    let (_, strtab, strtab_len) = section(shstrndx)?;
    let names = span(strtab, strtab_len)?;
    let mut sites = Vec::new();
    for i in 0..shnum {
        let (name_off, off, len) = section(i)?;
        let name = names
            .get(name_off as usize..)
            .and_then(|n| n.split(|b| *b == 0).next())
            .unwrap_or_default();
        if name != b"rewind_sites" {
            continue;
        }
        let data = span(off, len)?;
        for record in data.split(|b| *b == 0).filter(|r| r.len() > 1) {
            sites.push((
                record[0],
                String::from_utf8_lossy(&record[1..]).into_owned(),
            ));
        }
    }
    sites.sort();
    sites.dedup();
    Ok(sites)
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

    /// An ELF with a `rewind_sites` section, as a linker lays one out: the
    /// section names' table and the section, after the ELF header.
    fn elf_with_sites(records: &[u8]) -> Vec<u8> {
        let shstr = b"\0.shstrtab\0rewind_sites\0";
        let data_off = 64usize;
        let str_off = data_off + records.len();
        let sh_off = (str_off + shstr.len()).next_multiple_of(8);
        let mut elf = vec![0u8; sh_off + 3 * 64];
        elf[..6].copy_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1]);
        elf[0x28..0x30].copy_from_slice(&(sh_off as u64).to_le_bytes());
        elf[0x3a..0x3c].copy_from_slice(&64u16.to_le_bytes());
        elf[0x3c..0x3e].copy_from_slice(&3u16.to_le_bytes());
        elf[0x3e..0x40].copy_from_slice(&1u16.to_le_bytes());
        elf[data_off..str_off].copy_from_slice(records);
        elf[str_off..str_off + shstr.len()].copy_from_slice(shstr);
        let mut header = |i: usize, name: u32, off: usize, len: usize| {
            let at = sh_off + i * 64;
            elf[at..at + 4].copy_from_slice(&name.to_le_bytes());
            elf[at + 0x18..at + 0x20].copy_from_slice(&(off as u64).to_le_bytes());
            elf[at + 0x20..at + 0x28].copy_from_slice(&(len as u64).to_le_bytes());
        };
        header(1, 1, str_off, shstr.len());
        header(2, 11, data_off, records.len());
        elf
    }

    #[test]
    fn sites_come_from_the_rewind_sites_section() {
        let elf = elf_with_sites(b"\x01loop\0\x02slow-commit\0\x01loop\0");
        assert_eq!(
            sites_in_elf(&elf).expect("an ELF"),
            [(1, "loop".to_string()), (2, "slow-commit".to_string())]
        );
        assert!(sites_in_elf(b"#!/bin/sh").is_err());
        // A section header pointing past the address space is an error, not
        // a panic.
        let mut bad = elf.clone();
        bad[0x28..0x30].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(sites_in_elf(&bad).is_err());
    }
}
