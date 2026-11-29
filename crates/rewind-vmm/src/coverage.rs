//! The coverage region: guest RAM that probes, BUGGIFY sites and sanitizer
//! coverage counters write with plain stores, and the monitor reads in place.
//!
//! The monitor carves [`REGION_SIZE`] bytes out of the top of the guest's
//! RAM, below the framebuffer when there is one, and keeps them out of the
//! kernel's memory map: an e820 reserved range on x86-64, a gap in the
//! device tree's `/memory` node on arm64. It names the region in the shared
//! page (`cov_addr`, `cov_size`), and the guest kernel exposes it as
//! `/dev/rewind-cov`, which every process maps shared. A store into it makes
//! no exit, so it moves neither a step nor a schedule's perturbations, and
//! costs what a store costs. The region is RAM, so a keyframe, an in-memory
//! checkpoint, a rewind and a fork carry it like any other page, and two
//! runs of the same inputs leave the same bytes in it.
//!
//! # Layout
//!
//! All integers are little-endian. The layout is the guest SDKs' ABI
//! (`sdk/c/rewind.h`, `sdk/rust`, `sdk/python/rewind/guest.py`); a change
//! bumps [`VERSION`].
//!
//! | Offset    | Size   | What                                              |
//! | --------- | ------ | ------------------------------------------------- |
//! | `0x0000`  | 4 KiB  | Header (`HDR_*`)                                  |
//! | `0x1000`  | 32 KiB | Site table: [`SITES`] entries of [`SITE_SIZE`]    |
//! | `0x9000`  | 28 KiB | Name heap: site names, appended on first use      |
//! | `0x10000` | 64 KiB | Counter map: [`MAP_LEN`] saturating `u8` counters |
//!
//! The counter map is AFL's: 64 KiB of byte counters, which probes index by
//! a hash of their name and sanitizer edge counters by their index in the
//! binary's counter section, both modulo [`MAP_LEN`]. 64 KiB is AFL's size
//! for the same reasons: a program's probes (hundreds to thousands) rarely
//! share a slot, a program of up to tens of thousands of edges keeps most
//! of its edges apart, and the whole map is 16 pages, so a rewind restores
//! at most 16 pages of it and the monitor scans it in microseconds. A larger
//! binary aliases edges into shared slots, as AFL's map does.
//!
//! A site is a probe or a BUGGIFY call site, named by a string. Its entry
//! holds the 64-bit [`name_hash`] (0 for an empty entry), where its name is
//! in the heap, what kind of site it is, its BUGGIFY activation, how many
//! times BUGGIFY was asked there and how many times the probe was hit. The
//! table is open-addressed by the hash, probing linearly. A guest claims an
//! entry by a compare-and-swap of the hash from 0, then fills in the rest.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Bytes the coverage region takes at the top of guest RAM.
pub const REGION_SIZE: u64 = 128 << 10;

/// "RCOV", little-endian, at [`HDR_MAGIC`].
pub const MAGIC: u32 = u32::from_le_bytes(*b"RCOV");
/// The layout's version, at [`HDR_VERSION`].
pub const VERSION: u32 = 1;

pub const HDR_MAGIC: usize = 0;
pub const HDR_VERSION: usize = 4;
/// BUGGIFY's switch, `u32`, which the monitor writes: 0 off, 1 on.
pub const HDR_BUGGIFY_ENABLED: usize = 8;
/// The chance, in parts per million, that a site activates, `u32`.
pub const HDR_BUGGIFY_ACTIVATE_PPM: usize = 12;
/// The chance, in parts per million, that an active site fires on a call
/// that names no chance of its own, `u32`.
pub const HDR_BUGGIFY_FIRE_PPM: usize = 16;
/// The seed of BUGGIFY's draws, `u64`.
pub const HDR_BUGGIFY_SEED: usize = 24;
/// Bytes of the name heap in use, `u32`, which guests advance atomically.
pub const HDR_NAMES_USED: usize = 32;
/// Sites a full table had no entry for, `u32`.
pub const HDR_SITES_FULL: usize = 36;
/// Names the full heap had no room for, `u32`.
pub const HDR_NAMES_FULL: usize = 40;
/// Instrumented modules whose sanitizer counters were mapped onto the
/// counter map, `u32`.
pub const HDR_SANCOV_MODULES: usize = 44;
/// Of those, the modules whose counter section was not page aligned, so
/// the counters on its first and last partial pages stayed private, `u32`.
pub const HDR_SANCOV_PARTIAL: usize = 48;
/// Counters left private by partial pages, `u64`.
pub const HDR_SANCOV_LOST: usize = 56;

pub const SITES_OFFSET: usize = 0x1000;
pub const SITE_SIZE: usize = 32;
pub const SITES: usize = 1024;
pub const NAMES_OFFSET: usize = 0x9000;
pub const NAMES_LEN: usize = 0x7000;
pub const MAP_OFFSET: usize = 0x10000;
pub const MAP_LEN: usize = 0x10000;

/// Offsets within a site entry.
pub const SITE_HASH: usize = 0;
pub const SITE_NAME_OFF: usize = 8;
pub const SITE_NAME_LEN: usize = 12;
pub const SITE_KIND: usize = 14;
pub const SITE_STATE: usize = 15;
pub const SITE_CALLS: usize = 16;
pub const SITE_HITS: usize = 24;

/// Bits of a site's kind byte.
pub const KIND_PROBE: u8 = 1 << 0;
pub const KIND_BUGGIFY: u8 = 1 << 1;

/// A site's BUGGIFY activation: not yet drawn, drawn inactive, drawn
/// active. The monitor may write the last two itself to force a site.
pub const STATE_UNDRAWN: u8 = 0;
pub const STATE_INACTIVE: u8 = 1;
pub const STATE_ACTIVE: u8 = 2;

/// A name heap offset meaning "no name stored".
pub const NO_NAME: u32 = u32::MAX;

/// FDB's defaults: a quarter of sites activate, and an active site fires
/// on a quarter of its calls.
pub const DEFAULT_ACTIVATE_PPM: u32 = 250_000;
pub const DEFAULT_FIRE_PPM: u32 = 250_000;
const PPM: u64 = 1_000_000;

const _: () = assert!(SITES_OFFSET + SITES * SITE_SIZE == NAMES_OFFSET);
const _: () = assert!(NAMES_OFFSET + NAMES_LEN == MAP_OFFSET);
const _: () = assert!(MAP_OFFSET + MAP_LEN == REGION_SIZE as usize);
const _: () = assert!(MAP_LEN == 1 << 16);
const _: () = assert!(HDR_SANCOV_LOST + 8 <= SITES_OFFSET);

/// A site's name hash: 64-bit FNV-1a of its bytes, with 0 (an empty table
/// entry) moved to 1.
pub const fn name_hash(name: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut i = 0;
    while i < name.len() {
        h ^= name[i] as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
        i += 1;
    }
    if h == 0 { 1 } else { h }
}

/// The counter map slot a probe of hash `hash` counts in: the top 16 bits
/// of the hash through murmur3's finalizer. FNV-1a's own top bits barely
/// depend on a name's last byte, so `streak-1` and `streak-2` would share a
/// slot.
pub const fn probe_slot(hash: u64) -> usize {
    let mut z = hash;
    z ^= z >> 33;
    z = z.wrapping_mul(0xff51_afd7_ed55_8ccd);
    z ^= z >> 33;
    z = z.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    z ^= z >> 33;
    (z >> 48) as usize
}

/// The site table entry a hash's probing starts from.
pub const fn first_site(hash: u64) -> usize {
    (hash as usize) % SITES
}

/// A BUGGIFY draw, uniform over `u64`: the activation of the site of hash
/// `hash` under `seed` at `call` 0, its `call`th fire after.
pub const fn buggify_draw(seed: u64, hash: u64, call: u64) -> u64 {
    let mut z = seed ^ hash ^ call.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Whether a draw falls under a chance of `ppm` parts per million.
pub const fn draw_hits(draw: u64, ppm: u32) -> bool {
    draw % PPM < ppm as u64
}

/// Where a machine's coverage region is in guest physical memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageInfo {
    pub addr: u64,
    pub size: u32,
}

/// The header bytes the monitor writes into a fresh region at boot: the
/// magic, the version, and BUGGIFY off with FDB's default chances.
pub fn boot_header() -> [u8; HDR_BUGGIFY_SEED + 8] {
    let mut h = [0u8; HDR_BUGGIFY_SEED + 8];
    h[HDR_MAGIC..HDR_MAGIC + 4].copy_from_slice(&MAGIC.to_le_bytes());
    h[HDR_VERSION..HDR_VERSION + 4].copy_from_slice(&VERSION.to_le_bytes());
    h[HDR_BUGGIFY_ACTIVATE_PPM..HDR_BUGGIFY_ACTIVATE_PPM + 4]
        .copy_from_slice(&DEFAULT_ACTIVATE_PPM.to_le_bytes());
    h[HDR_BUGGIFY_FIRE_PPM..HDR_BUGGIFY_FIRE_PPM + 4]
        .copy_from_slice(&DEFAULT_FIRE_PPM.to_le_bytes());
    h
}

/// BUGGIFY's settings in a region's header, which the monitor writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuggifyConfig {
    pub enabled: bool,
    pub seed: u64,
    pub activate_ppm: u32,
    pub fire_ppm: u32,
}

impl Default for BuggifyConfig {
    fn default() -> BuggifyConfig {
        BuggifyConfig {
            enabled: false,
            seed: 0,
            activate_ppm: DEFAULT_ACTIVATE_PPM,
            fire_ppm: DEFAULT_FIRE_PPM,
        }
    }
}

impl BuggifyConfig {
    /// The header bytes from [`HDR_BUGGIFY_ENABLED`] through the seed.
    pub fn encode(&self) -> [u8; HDR_BUGGIFY_SEED + 8 - HDR_BUGGIFY_ENABLED] {
        let mut b = [0u8; HDR_BUGGIFY_SEED + 8 - HDR_BUGGIFY_ENABLED];
        let at = |off: usize| off - HDR_BUGGIFY_ENABLED;
        b[at(HDR_BUGGIFY_ENABLED)..at(HDR_BUGGIFY_ENABLED) + 4]
            .copy_from_slice(&u32::from(self.enabled).to_le_bytes());
        b[at(HDR_BUGGIFY_ACTIVATE_PPM)..at(HDR_BUGGIFY_ACTIVATE_PPM) + 4]
            .copy_from_slice(&self.activate_ppm.to_le_bytes());
        b[at(HDR_BUGGIFY_FIRE_PPM)..at(HDR_BUGGIFY_FIRE_PPM) + 4]
            .copy_from_slice(&self.fire_ppm.to_le_bytes());
        b[at(HDR_BUGGIFY_SEED)..at(HDR_BUGGIFY_SEED) + 8]
            .copy_from_slice(&self.seed.to_le_bytes());
        b
    }
}

/// One site as a region's table holds it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Site {
    pub hash: u64,
    /// The name, when the heap had room for it.
    pub name: Option<String>,
    pub kind: u8,
    pub state: u8,
    /// Times BUGGIFY was asked here while the site was active.
    pub calls: u64,
    /// Times the probe was hit.
    pub hits: u64,
}

impl Site {
    /// The name, or the hash in hex where no name was stored.
    pub fn label(&self) -> String {
        self.name
            .clone()
            .unwrap_or_else(|| format!("#{:016x}", self.hash))
    }
}

/// What the guest's SDKs counted that did not fit, and how its sanitizer
/// counters were mapped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegionStats {
    pub sites_full: u32,
    pub names_full: u32,
    pub sancov_modules: u32,
    pub sancov_partial: u32,
    pub sancov_lost: u64,
}

fn u32_at(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().expect("four bytes"))
}

fn u64_at(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off + 8].try_into().expect("eight bytes"))
}

/// One node's coverage as of a moment: the counter map, the sites, and the
/// stats, read from its region (and from the regions of the node's earlier
/// boots, which a crash would otherwise wipe; see [`Coverage::absorb`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Coverage {
    pub map: Vec<u8>,
    /// Sites by hash.
    pub sites: BTreeMap<u64, Site>,
    pub stats: RegionStats,
    /// BUGGIFY's settings as the region's header held them.
    pub buggify: BuggifyConfig,
}

impl Default for Coverage {
    fn default() -> Coverage {
        Coverage {
            map: vec![0; MAP_LEN],
            sites: BTreeMap::new(),
            stats: RegionStats::default(),
            buggify: BuggifyConfig::default(),
        }
    }
}

impl Coverage {
    /// Parses a region's bytes, or None when the region holds no valid
    /// header (a guest that never got to boot it).
    pub fn parse(region: &[u8]) -> Option<Coverage> {
        if region.len() < REGION_SIZE as usize
            || u32_at(region, HDR_MAGIC) != MAGIC
            || u32_at(region, HDR_VERSION) != VERSION
        {
            return None;
        }
        let names = &region[NAMES_OFFSET..NAMES_OFFSET + NAMES_LEN];
        let mut sites = BTreeMap::new();
        for i in 0..SITES {
            let e = &region[SITES_OFFSET + i * SITE_SIZE..SITES_OFFSET + (i + 1) * SITE_SIZE];
            let hash = u64_at(e, SITE_HASH);
            if hash == 0 {
                continue;
            }
            let name_off = u32_at(e, SITE_NAME_OFF);
            let name_len = u16::from_le_bytes([e[SITE_NAME_LEN], e[SITE_NAME_LEN + 1]]) as usize;
            // A site claimed but not named yet reads as nameless, as one
            // the heap had no room for does.
            let name = (name_off != NO_NAME && name_len > 0)
                .then(|| names.get(name_off as usize..name_off as usize + name_len))
                .flatten()
                .map(|b| String::from_utf8_lossy(b).into_owned());
            sites.insert(
                hash,
                Site {
                    hash,
                    name,
                    kind: e[SITE_KIND],
                    state: e[SITE_STATE],
                    calls: u64_at(e, SITE_CALLS),
                    hits: u64_at(e, SITE_HITS),
                },
            );
        }
        Some(Coverage {
            map: region[MAP_OFFSET..MAP_OFFSET + MAP_LEN].to_vec(),
            sites,
            stats: RegionStats {
                sites_full: u32_at(region, HDR_SITES_FULL),
                names_full: u32_at(region, HDR_NAMES_FULL),
                sancov_modules: u32_at(region, HDR_SANCOV_MODULES),
                sancov_partial: u32_at(region, HDR_SANCOV_PARTIAL),
                sancov_lost: u64_at(region, HDR_SANCOV_LOST),
            },
            buggify: BuggifyConfig {
                enabled: u32_at(region, HDR_BUGGIFY_ENABLED) != 0,
                seed: u64_at(region, HDR_BUGGIFY_SEED),
                activate_ppm: u32_at(region, HDR_BUGGIFY_ACTIVATE_PPM),
                fire_ppm: u32_at(region, HDR_BUGGIFY_FIRE_PPM),
            },
        })
    }

    /// Adds `other`, an earlier boot's coverage, into this one: counters
    /// saturate, hits and calls add, and a site keeps the latest boot's
    /// activation where it has one.
    pub fn absorb(&mut self, other: &Coverage) {
        for (a, b) in self.map.iter_mut().zip(&other.map) {
            *a = a.saturating_add(*b);
        }
        for (hash, site) in &other.sites {
            let entry = self.sites.entry(*hash).or_insert_with(|| Site {
                calls: 0,
                hits: 0,
                state: STATE_UNDRAWN,
                ..site.clone()
            });
            entry.name = entry.name.take().or_else(|| site.name.clone());
            entry.kind |= site.kind;
            entry.calls = entry.calls.saturating_add(site.calls);
            entry.hits = entry.hits.saturating_add(site.hits);
            if entry.state == STATE_UNDRAWN {
                entry.state = site.state;
            }
        }
        let s = &mut self.stats;
        s.sites_full = s.sites_full.saturating_add(other.stats.sites_full);
        s.names_full = s.names_full.saturating_add(other.stats.names_full);
        s.sancov_modules = s.sancov_modules.saturating_add(other.stats.sancov_modules);
        s.sancov_partial = s.sancov_partial.saturating_add(other.stats.sancov_partial);
        s.sancov_lost = s.sancov_lost.saturating_add(other.stats.sancov_lost);
    }

    /// The probes hit, by name, with their hit counts.
    pub fn probes(&self) -> BTreeMap<String, u64> {
        self.sites
            .values()
            .filter(|s| s.kind & KIND_PROBE != 0 && s.hits > 0)
            .map(|s| (s.label(), s.hits))
            .collect()
    }

    /// The BUGGIFY sites drawn, by name, with whether each is active.
    pub fn buggify_sites(&self) -> BTreeMap<String, bool> {
        self.sites
            .values()
            .filter(|s| s.kind & KIND_BUGGIFY != 0 && s.state != STATE_UNDRAWN)
            .map(|s| (s.label(), s.state == STATE_ACTIVE))
            .collect()
    }
}

/// The offset in a region of the table entry holding `hash`, if the
/// region's table has one: what the monitor writes a site's state at to
/// force it on or off.
pub fn site_offset(region: &[u8], hash: u64) -> Option<usize> {
    let start = first_site(hash);
    for i in 0..SITES {
        let off = SITES_OFFSET + ((start + i) % SITES) * SITE_SIZE;
        match u64_at(region, off + SITE_HASH) {
            0 => return None,
            h if h == hash => return Some(off),
            _ => {}
        }
    }
    None
}

/// Every backend's machine keeps its devices in `dev`, so one impl serves
/// them all.
#[cfg(any(
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_os = "linux", target_arch = "aarch64"),
    all(target_os = "macos", target_arch = "aarch64"),
))]
impl crate::Machine {
    /// Where the machine's coverage region is, if it reserves one.
    pub fn coverage_region(&self) -> Option<CoverageInfo> {
        self.dev.cov_region
    }

    /// The coverage region's bytes, read straight from guest RAM: no exit,
    /// nothing asked of the guest. None on a machine without one.
    pub fn read_coverage_region(&self) -> anyhow::Result<Option<Vec<u8>>> {
        let Some(info) = self.dev.cov_region else {
            return Ok(None);
        };
        let mut bytes = vec![0u8; info.size as usize];
        self.dev.ram_read(info.addr, &mut bytes)?;
        Ok(Some(bytes))
    }

    /// The machine's coverage, parsed from its region. None on a machine
    /// without one, or whose region holds no header yet.
    pub fn coverage(&self) -> anyhow::Result<Option<Coverage>> {
        Ok(self
            .read_coverage_region()?
            .and_then(|bytes| Coverage::parse(&bytes)))
    }

    /// Writes `bytes` `offset` bytes into the coverage region, noting the
    /// pages for keyframes and checkpoints as the monitor's own writes.
    pub fn write_coverage_region(&mut self, offset: usize, bytes: &[u8]) -> anyhow::Result<()> {
        let Some(info) = self.dev.cov_region else {
            anyhow::bail!("this machine has no coverage region");
        };
        if offset
            .checked_add(bytes.len())
            .is_none_or(|end| end > info.size as usize)
        {
            anyhow::bail!(
                "{} bytes at {offset} run past the {}-byte coverage region",
                bytes.len(),
                info.size
            );
        }
        self.dev.ram_write(info.addr + offset as u64, bytes)
    }

    /// Writes BUGGIFY's settings into the region's header, which the guest
    /// SDKs read on every BUGGIFY call. A no-op on a machine without one.
    pub fn set_buggify(&mut self, cfg: &BuggifyConfig) -> anyhow::Result<()> {
        if self.dev.cov_region.is_none() {
            return Ok(());
        }
        self.write_coverage_region(HDR_BUGGIFY_ENABLED, &cfg.encode())
    }

    /// Forces the BUGGIFY site of name hash `hash` on or off, where the
    /// guest has already made its table entry. Returns whether it had.
    pub fn force_buggify_site(&mut self, hash: u64, active: bool) -> anyhow::Result<bool> {
        let Some(region) = self.read_coverage_region()? else {
            return Ok(false);
        };
        let Some(off) = site_offset(&region, hash) else {
            return Ok(false);
        };
        let state = if active { STATE_ACTIVE } else { STATE_INACTIVE };
        self.write_coverage_region(off + SITE_STATE, &[state])?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A guest SDK's view of the region, written the way the C, Rust and
    /// Python SDKs write it, so the parser is tested against the layout
    /// they share.
    struct Guest(Vec<u8>);

    impl Guest {
        fn booted() -> Guest {
            let mut r = vec![0u8; REGION_SIZE as usize];
            r[..HDR_BUGGIFY_SEED + 8].copy_from_slice(&boot_header());
            Guest(r)
        }

        fn site(&mut self, name: &str, kind: u8) -> usize {
            let hash = name_hash(name.as_bytes());
            let start = first_site(hash);
            for i in 0..SITES {
                let off = SITES_OFFSET + ((start + i) % SITES) * SITE_SIZE;
                let h = u64_at(&self.0, off);
                if h == hash {
                    self.0[off + SITE_KIND] |= kind;
                    return off;
                }
                if h == 0 {
                    self.0[off..off + 8].copy_from_slice(&hash.to_le_bytes());
                    let used = u32_at(&self.0, HDR_NAMES_USED) as usize;
                    let dst = NAMES_OFFSET + used;
                    self.0[dst..dst + name.len()].copy_from_slice(name.as_bytes());
                    self.0[HDR_NAMES_USED..HDR_NAMES_USED + 4]
                        .copy_from_slice(&((used + name.len()) as u32).to_le_bytes());
                    self.0[off + SITE_NAME_OFF..off + SITE_NAME_OFF + 4]
                        .copy_from_slice(&(used as u32).to_le_bytes());
                    self.0[off + SITE_NAME_LEN..off + SITE_NAME_LEN + 2]
                        .copy_from_slice(&(name.len() as u16).to_le_bytes());
                    self.0[off + SITE_KIND] = kind;
                    return off;
                }
            }
            panic!("table full");
        }

        fn probe(&mut self, name: &str) {
            let off = self.site(name, KIND_PROBE);
            let hits = u64_at(&self.0, off + SITE_HITS) + 1;
            self.0[off + SITE_HITS..off + SITE_HITS + 8].copy_from_slice(&hits.to_le_bytes());
            let slot = MAP_OFFSET + probe_slot(name_hash(name.as_bytes()));
            self.0[slot] = self.0[slot].saturating_add(1);
        }
    }

    #[test]
    fn parses_probes_and_sites_the_sdks_write() {
        let mut g = Guest::booted();
        for _ in 0..3 {
            g.probe("recovery-complete");
        }
        g.probe("leader-elected");
        let cov = Coverage::parse(&g.0).expect("valid region");
        assert_eq!(
            cov.probes(),
            BTreeMap::from([
                ("leader-elected".to_string(), 1),
                ("recovery-complete".to_string(), 3)
            ])
        );
        let slot = probe_slot(name_hash(b"recovery-complete"));
        assert_eq!(cov.map[slot], 3);
        assert_eq!(cov.map.iter().map(|&c| u32::from(c)).sum::<u32>(), 4);
    }

    #[test]
    fn rejects_a_region_without_the_header() {
        assert_eq!(Coverage::parse(&vec![0u8; REGION_SIZE as usize]), None);
    }

    #[test]
    fn absorbing_an_earlier_boot_adds_and_saturates() {
        let mut before = Guest::booted();
        for _ in 0..200 {
            before.probe("p");
        }
        let mut after = Guest::booted();
        for _ in 0..100 {
            after.probe("p");
        }
        let mut cov = Coverage::parse(&after.0).unwrap();
        cov.absorb(&Coverage::parse(&before.0).unwrap());
        assert_eq!(cov.probes(), BTreeMap::from([("p".to_string(), 300)]));
        assert_eq!(cov.map[probe_slot(name_hash(b"p"))], 255);
    }

    #[test]
    fn site_offset_finds_the_entry_to_force() {
        let mut g = Guest::booted();
        let off = g.site("slow-commit", KIND_BUGGIFY);
        assert_eq!(site_offset(&g.0, name_hash(b"slow-commit")), Some(off));
        assert_eq!(site_offset(&g.0, name_hash(b"never-seen")), None);
    }

    #[test]
    fn buggify_header_encodes_at_its_offsets() {
        let mut r = vec![0u8; REGION_SIZE as usize];
        r[..HDR_BUGGIFY_SEED + 8].copy_from_slice(&boot_header());
        let cfg = BuggifyConfig {
            enabled: true,
            seed: 0x0102_0304_0506_0708,
            activate_ppm: 1,
            fire_ppm: 2,
        };
        r[HDR_BUGGIFY_ENABLED..HDR_BUGGIFY_SEED + 8].copy_from_slice(&cfg.encode());
        assert_eq!(u32_at(&r, HDR_MAGIC), MAGIC);
        assert_eq!(u32_at(&r, HDR_BUGGIFY_ENABLED), 1);
        assert_eq!(u32_at(&r, HDR_BUGGIFY_ACTIVATE_PPM), 1);
        assert_eq!(u32_at(&r, HDR_BUGGIFY_FIRE_PPM), 2);
        assert_eq!(u64_at(&r, HDR_BUGGIFY_SEED), 0x0102_0304_0506_0708);
    }

    /// The draws the SDKs make: about a quarter of sites activate at the
    /// default chance, and the same seed draws the same sites.
    #[test]
    fn buggify_activation_is_a_quarter_and_repeats() {
        let active = |seed| {
            (0..4000u32)
                .filter(|i| {
                    let h = name_hash(format!("site-{i}").as_bytes());
                    draw_hits(buggify_draw(seed, h, 0), DEFAULT_ACTIVATE_PPM)
                })
                .count()
        };
        // The Python SDK's draw gives the same counts (sdk/python/rewind/cov.py).
        assert_eq!(active(7), 1006);
        assert_eq!(active(8), 1002);
    }

    /// The hash the SDKs compute at compile time, pinned so a change to any
    /// of them shows up here.
    #[test]
    fn name_hash_is_fnv1a() {
        assert_eq!(name_hash(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(name_hash(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(probe_slot(name_hash(b"a")), 0x82a2);
    }

    /// Names that differ only in their last byte get slots of their own.
    #[test]
    fn last_byte_names_do_not_share_slots() {
        let slots: std::collections::BTreeSet<usize> = (1..=12)
            .map(|i| probe_slot(name_hash(format!("streak-{i}").as_bytes())))
            .collect();
        assert_eq!(slots.len(), 12);
    }
}
