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
//! | Offset    | Size       | What                                            |
//! | --------- | ---------- | ----------------------------------------------- |
//! | `0x0000`  | 2 KiB      | Header (`HDR_*`)                                |
//! | `0x0800`  | 2 KiB      | Module table: [`MODULES`] of [`MODULE_SIZE`]    |
//! | `0x1000`  | 32 KiB     | Site table: [`SITES`] entries of [`SITE_SIZE`]  |
//! | `0x9000`  | 28 KiB     | Name heap: site names, appended on first use    |
//! | `0x10000` | 96 KiB     | Event log: [`EVENTS`] of [`EVENT_SIZE`]         |
//! | `0x28000` | to the end | Counter space: modules' edge counters           |
//!
//! The first [`CONTROL_LEN`] bytes are what probes and BUGGIFY use; the
//! counter space after them is the sanitizer's.
//!
//! A site is a probe or a BUGGIFY call site, named by a string. Its entry
//! holds the 64-bit [`name_hash`] (0 for an empty entry), where its name is
//! in the heap, what kind of site it is, its BUGGIFY activation, how many
//! times BUGGIFY was asked there and how many times the probe was hit. The
//! table is open-addressed by the hash, probing linearly. A guest claims an
//! entry by a compare-and-swap of the hash from 0, then fills in the rest.
//! A probe's hit count is exact (64 bits) and its own: no two probes, and
//! no probe and edge, share a counter.
//!
//! When a probe's count enters a new hit-count [`bucket`] (its first hit,
//! its second, its fourth, its eighth...), the SDK appends an event to the
//! log: the probe, the bucket, and the time in [`HDR_NOW_NS`], which the
//! monitor sets to the node's virtual clock before every slice it runs the
//! node for (and the cluster turns into cluster time as it reads them). That is at most eight events per probe, so the log costs the
//! hot path one comparison, and it tells the host when each probe feature
//! was first reached to within a slice, with no sampling. A guest claims a
//! slot by advancing [`HDR_EVENTS_USED`], writes the time and the bucket,
//! and writes the hash last, so a slot whose hash is 0 is not filled yet.
//! The log fills up rather than wrapping: what a full log could not take,
//! the count past [`EVENTS`] says.
//!
//! A module is one instrumented binary or library's sanitizer counter
//! section, the compiler's byte per edge. The guest names it by a key of its
//! own making (the C and Rust SDKs hash the program's path, the section's
//! length and which of the process's sections it is), claims the module's
//! entry by a compare-and-swap of the key from 0, takes a page-aligned run
//! of the counter space by advancing [`HDR_COUNTERS_USED`], and maps that
//! run over the section's pages, so the compiler's increments land in it.
//! Another process of the same program finds the entry and maps the same
//! run. Each edge thus has a counter of its own, and its index in the run is
//! its index in the binary's counter section (and pc-table): nothing
//! aliases, whatever the binary's size, until the counter space runs out,
//! which [`HDR_MODULES_FULL`] counts.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Bytes the coverage region takes at the top of guest RAM: 160 KiB of
/// control and the rest counters, room for nearly four million edges.
/// Pages no guest writes stay zero, cost nothing to checkpoint, and the
/// monitor reads only the counter space modules have claimed.
pub const REGION_SIZE: u64 = 4 << 20;

/// "RCOV", little-endian, at [`HDR_MAGIC`].
pub const MAGIC: u32 = u32::from_le_bytes(*b"RCOV");
/// The layout's version, at [`HDR_VERSION`].
pub const VERSION: u32 = 3;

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
/// counter space, `u32`: once per process that maps one.
pub const HDR_SANCOV_MODULES: usize = 44;
/// Of those, the modules whose counter section was not page aligned, so
/// the counters on its first and last partial pages stayed private, `u32`.
pub const HDR_SANCOV_PARTIAL: usize = 48;
/// Counters left private by partial pages, `u64`.
pub const HDR_SANCOV_LOST: usize = 56;
/// Bytes of the counter space modules have claimed, `u32`, which guests
/// advance atomically by whole pages.
pub const HDR_COUNTERS_USED: usize = 64;
/// Modules the module table or the counter space had no room for, `u32`.
pub const HDR_MODULES_FULL: usize = 68;
/// The node's virtual clock in nanoseconds as of the slice it runs, `u64`,
/// which the monitor writes: what an event says it happened at.
pub const HDR_NOW_NS: usize = 72;
/// Event log slots claimed, `u32`, which guests advance atomically; past
/// [`EVENTS`], the events a full log dropped.
pub const HDR_EVENTS_USED: usize = 80;

pub const MODULES_OFFSET: usize = 0x800;
pub const MODULE_SIZE: usize = 32;
pub const MODULES: usize = 64;
/// Offsets within a module entry: its key (`u64`, 0 for an empty entry),
/// its run's offset in the counter space and its length in bytes (`u32`
/// each), and its state (`u32`).
pub const MOD_KEY: usize = 0;
pub const MOD_OFFSET: usize = 8;
pub const MOD_LEN: usize = 12;
pub const MOD_STATE: usize = 16;
/// A module's state: claimed but not ready, its run mapped, no room.
pub const MODULE_CLAIMING: u32 = 0;
pub const MODULE_READY: u32 = 1;
pub const MODULE_NO_ROOM: u32 = 2;

pub const SITES_OFFSET: usize = 0x1000;
pub const SITE_SIZE: usize = 32;
pub const SITES: usize = 1024;
pub const NAMES_OFFSET: usize = 0x9000;
pub const NAMES_LEN: usize = 0x7000;
pub const EVENTS_OFFSET: usize = 0x10000;
pub const EVENT_SIZE: usize = 24;
pub const EVENTS: usize = 4096;
/// Offsets within an event: the probe's name hash (`u64`, written last),
/// the time (`u64`) and the bucket's bit (`u8`).
pub const EV_HASH: usize = 0;
pub const EV_TIME: usize = 8;
pub const EV_BUCKET: usize = 16;
/// The header, the tables, the heap and the event log: what probes and
/// BUGGIFY map.
pub const CONTROL_LEN: usize = 0x28000;
pub const COUNTERS_OFFSET: usize = CONTROL_LEN;
pub const COUNTERS_LEN: usize = REGION_SIZE as usize - COUNTERS_OFFSET;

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
/// A continuous progress probe (`probe_max` / `probe_min`): `SITE_HITS` holds
/// the highest `u64` value observed, `SITE_CALLS` the virtual timestamp when
/// that peak was reached, and `SITE_STATE` is 1 once any value is recorded.
pub const KIND_MAX: u8 = 1 << 2;

/// Domain-separation salt XORed onto [`name_hash`] for [`KIND_MAX`] sites so
/// a max-probe and a regular probe sharing a name never alias a table entry.
pub const MAX_HASH_SALT: u64 = 0x4d41_585f_5052_4f42;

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

const _: () = assert!(HDR_EVENTS_USED + 4 <= MODULES_OFFSET);
const _: () = assert!(MODULES_OFFSET + MODULES * MODULE_SIZE == SITES_OFFSET);
const _: () = assert!(SITES_OFFSET + SITES * SITE_SIZE == NAMES_OFFSET);
const _: () = assert!(NAMES_OFFSET + NAMES_LEN == EVENTS_OFFSET);
const _: () = assert!(EVENTS_OFFSET + EVENTS * EVENT_SIZE == CONTROL_LEN);
const _: () = assert!(MOD_STATE + 4 <= MODULE_SIZE);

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

/// A [`KIND_MAX`] site's table hash: [`name_hash`] XORed with
/// [`MAX_HASH_SALT`], with 0 moved to 1.
pub const fn max_hash(name: &[u8]) -> u64 {
    let h = name_hash(name) ^ MAX_HASH_SALT;
    if h == 0 { 1 } else { h }
}

/// AFL's buckets of a hit count, one bit each: 1, 2, 3, 4-7, 8-15, 16-31,
/// 32-127 and 128 or more. A count of 0 sets none. The SDKs compute the
/// same to know when a probe's count enters a new one.
pub const fn bucket(count: u64) -> u8 {
    match count {
        0 => 0,
        1 => 1 << 0,
        2 => 1 << 1,
        3 => 1 << 2,
        4..=7 => 1 << 3,
        8..=15 => 1 << 4,
        16..=31 => 1 << 5,
        32..=127 => 1 << 6,
        _ => 1 << 7,
    }
}

/// The minimum hit count that enters a given single-bit AFL bucket.
const fn bucket_min_hits(bucket_bit: u8) -> u64 {
    match bucket_bit {
        1 => 1,
        2 => 2,
        4 => 3,
        8 => 4,
        16 => 8,
        32 => 16,
        64 => 32,
        128 => 128,
        _ => 0,
    }
}

/// Bitmask of every AFL bucket bit reachable with `count` hits.
const fn buckets_up_to(count: u64) -> u8 {
    let b = bucket(count);
    if b == 0 { 0 } else { b | (b - 1) }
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
        b[at(HDR_BUGGIFY_SEED)..at(HDR_BUGGIFY_SEED) + 8].copy_from_slice(&self.seed.to_le_bytes());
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
    pub modules_full: u32,
    /// Events a full log dropped.
    pub events_dropped: u64,
}

impl RegionStats {
    /// Adds another region's stats in.
    pub fn add(&mut self, other: &RegionStats) {
        self.sites_full = self.sites_full.saturating_add(other.sites_full);
        self.names_full = self.names_full.saturating_add(other.names_full);
        self.sancov_modules = self.sancov_modules.saturating_add(other.sancov_modules);
        self.sancov_partial = self.sancov_partial.saturating_add(other.sancov_partial);
        self.sancov_lost = self.sancov_lost.saturating_add(other.sancov_lost);
        self.modules_full = self.modules_full.saturating_add(other.modules_full);
        self.events_dropped = self.events_dropped.saturating_add(other.events_dropped);
    }
}

fn u32_at(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().expect("four bytes"))
}

fn u64_at(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off + 8].try_into().expect("eight bytes"))
}

/// A probe's count entering a bucket, as the event log holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Event {
    pub hash: u64,
    /// The bucket's bit (see [`bucket`]).
    pub bucket: u8,
    /// When it happened, to within a slice: the node's virtual clock as
    /// the region holds it, cluster time once the cluster has read it.
    pub time_ns: u64,
}

/// One node's coverage as of a moment: the modules' edge counters, the
/// sites, and the stats, read from its region (and from the regions of the
/// node's earlier boots, which a crash would otherwise wipe; see
/// [`Coverage::absorb`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Coverage {
    /// Each module's counters, by its key: one byte per edge, in the order
    /// of the binary's counter section.
    pub edges: BTreeMap<u64, Vec<u8>>,
    /// Sites by hash.
    pub sites: BTreeMap<u64, Site>,
    pub stats: RegionStats,
    /// BUGGIFY's settings as the region's header held them.
    pub buggify: BuggifyConfig,
    /// The probes' bucket crossings, in the order they were logged.
    pub events: Vec<Event>,
}

impl Coverage {
    /// Parses a region's bytes, or None when the region holds no valid
    /// header (a guest that never got to boot it). The bytes need only run
    /// through the claimed counter space ([`used_len`]).
    pub fn parse(region: &[u8]) -> Option<Coverage> {
        if region.len() < CONTROL_LEN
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
        let mut edges = BTreeMap::new();
        for i in 0..MODULES {
            let e = &region[MODULES_OFFSET + i * MODULE_SIZE..MODULES_OFFSET + (i + 1) * MODULE_SIZE];
            let key = u64_at(e, MOD_KEY);
            if key == 0 || u32_at(e, MOD_STATE) != MODULE_READY {
                continue;
            }
            let off = u32_at(e, MOD_OFFSET) as usize;
            let len = u32_at(e, MOD_LEN) as usize;
            let run = off
                .checked_add(len)
                .filter(|end| *end <= COUNTERS_LEN)
                .and_then(|end| region.get(COUNTERS_OFFSET + off..COUNTERS_OFFSET + end));
            if let Some(run) = run {
                edges.insert(key, run.to_vec());
            }
        }
        let claimed = u32_at(region, HDR_EVENTS_USED) as usize;
        let events = (0..claimed.min(EVENTS))
            .map(|i| &region[EVENTS_OFFSET + i * EVENT_SIZE..EVENTS_OFFSET + (i + 1) * EVENT_SIZE])
            .filter(|e| u64_at(e, EV_HASH) != 0)
            .map(|e| Event {
                hash: u64_at(e, EV_HASH),
                bucket: e[EV_BUCKET],
                time_ns: u64_at(e, EV_TIME),
            })
            .collect();
        Some(Coverage {
            edges,
            sites,
            events,
            stats: RegionStats {
                sites_full: u32_at(region, HDR_SITES_FULL),
                names_full: u32_at(region, HDR_NAMES_FULL),
                sancov_modules: u32_at(region, HDR_SANCOV_MODULES),
                sancov_partial: u32_at(region, HDR_SANCOV_PARTIAL),
                sancov_lost: u64_at(region, HDR_SANCOV_LOST),
                modules_full: u32_at(region, HDR_MODULES_FULL),
                events_dropped: claimed.saturating_sub(EVENTS) as u64,
            },
            buggify: BuggifyConfig {
                enabled: u32_at(region, HDR_BUGGIFY_ENABLED) != 0,
                seed: u64_at(region, HDR_BUGGIFY_SEED),
                activate_ppm: u32_at(region, HDR_BUGGIFY_ACTIVATE_PPM),
                fire_ppm: u32_at(region, HDR_BUGGIFY_FIRE_PPM),
            },
        })
    }

    /// Adds `other`, an earlier boot's coverage, into this one: a module's
    /// counters saturate, hits and calls add, and a site keeps the latest
    /// boot's activation where it has one.
    pub fn absorb(&mut self, other: &Coverage) {
        for (key, counters) in &other.edges {
            let mine = self.edges.entry(*key).or_default();
            if mine.len() < counters.len() {
                mine.resize(counters.len(), 0);
            }
            for (a, b) in mine.iter_mut().zip(counters) {
                *a = a.saturating_add(*b);
            }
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
            if entry.kind & KIND_MAX != 0 {
                if site.state != 0 {
                    if entry.state == 0 || site.hits > entry.hits {
                        entry.hits = site.hits;
                        entry.calls = site.calls;
                        entry.state = 1;
                    } else if site.hits == entry.hits {
                        entry.calls = entry.calls.min(site.calls);
                    }
                }
            } else {
                entry.calls = entry.calls.saturating_add(site.calls);
                entry.hits = entry.hits.saturating_add(site.hits);
                if entry.state == STATE_UNDRAWN {
                    entry.state = site.state;
                }
            }
        }
        self.stats.add(&other.stats);
        let mut reached: BTreeMap<u64, u8> = other
            .sites
            .iter()
            .filter(|(_, s)| s.hits > 0)
            .map(|(&h, s)| (h, buckets_up_to(s.hits)))
            .collect();
        let mut events = other.events.clone();
        for e in std::mem::take(&mut self.events) {
            let earlier_hits = other.sites.get(&e.hash).map_or(0, |s| s.hits);
            if earlier_hits == 0 {
                *reached.entry(e.hash).or_insert(0) |= e.bucket;
                events.push(e);
                continue;
            }
            let delta = bucket_min_hits(e.bucket);
            if delta == 0 {
                continue;
            }
            let cum = earlier_hits.saturating_add(delta);
            let done = reached.entry(e.hash).or_insert(0);
            let new_bits = buckets_up_to(cum) & !*done;
            for bit in 0..8u8 {
                let b = 1u8 << bit;
                if new_bits & b != 0 {
                    events.push(Event {
                        hash: e.hash,
                        bucket: b,
                        time_ns: e.time_ns,
                    });
                }
            }
            *done |= new_bits;
        }
        self.events = events;
    }

    /// When each probe first entered each bucket, by (hash, bucket bit).
    pub fn first_crossings(&self) -> BTreeMap<(u64, u8), u64> {
        let mut out: BTreeMap<(u64, u8), u64> = BTreeMap::new();
        for e in &self.events {
            let t = out.entry((e.hash, e.bucket)).or_insert(e.time_ns);
            *t = (*t).min(e.time_ns);
        }
        out
    }

    /// Edges taken at least once, over every module.
    pub fn edges_reached(&self) -> usize {
        self.edges.values().flatten().filter(|c| **c != 0).count()
    }

    /// The probes hit, by name, with their hit counts.
    pub fn probes(&self) -> BTreeMap<String, u64> {
        self.sites
            .values()
            .filter(|s| s.kind & KIND_PROBE != 0 && s.hits > 0)
            .map(|s| (s.label(), s.hits))
            .collect()
    }

    /// The continuous max-probes recorded, by name, with their peak values.
    pub fn max_probes(&self) -> BTreeMap<String, u64> {
        self.sites
            .values()
            .filter(|s| s.kind & KIND_MAX != 0 && s.state != 0)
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

/// How many of a region's leading bytes hold anything to read, from its
/// first [`CONTROL_LEN`]: the control and the counter space modules claimed.
pub fn used_len(control: &[u8]) -> usize {
    CONTROL_LEN + (u32_at(control, HDR_COUNTERS_USED) as usize).min(COUNTERS_LEN)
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

/// Offsets of the `SITE_STATE` bytes in `region` for every BUGGIFY site that
/// has already drawn its active/inactive state, so branching in place can
/// reset them to [`STATE_UNDRAWN`] for the new branch's seed.
pub fn drawn_buggify_state_offsets(region: &[u8]) -> Vec<usize> {
    if region.len() < CONTROL_LEN
        || u32_at(region, HDR_MAGIC) != MAGIC
        || u32_at(region, HDR_VERSION) != VERSION
    {
        return Vec::new();
    }
    let mut out = Vec::new();
    for i in 0..SITES {
        let off = SITES_OFFSET + i * SITE_SIZE;
        if u64_at(region, off + SITE_HASH) != 0
            && region[off + SITE_KIND] & KIND_BUGGIFY != 0
            && region[off + SITE_STATE] != STATE_UNDRAWN
        {
            out.push(off + SITE_STATE);
        }
    }
    out
}

/// Number of active sanitizer edge counter bytes currently mapped in `region`
/// (`0` when `region` is uninitialized or has no counters).
pub fn active_counters_len(region: &[u8]) -> usize {
    if region.len() < CONTROL_LEN
        || u32_at(region, HDR_MAGIC) != MAGIC
        || u32_at(region, HDR_VERSION) != VERSION
    {
        return 0;
    }
    (u32_at(region, HDR_COUNTERS_USED) as usize).min(COUNTERS_LEN)
}

/// Seeds carried probe sites from `carry` into a freshly booted coverage
/// `region` so subsequent guest increments cross cumulative AFL hit-count
/// buckets at their exact slice timestamps.
///
/// For each site with `KIND_PROBE` and `hits > 0` that fits in `region`'s site
/// table, writes the entry with `SITE_KIND = KIND_PROBE`,
/// `SITE_STATE = STATE_UNDRAWN`, `SITE_CALLS = 0`, and `SITE_HITS = site.hits`,
/// then sets `site.hits = 0` in `carry` so a later [`Coverage::absorb`] does
/// not double-count those hits while still keeping `carry`'s events, edges,
/// BUGGIFY sites, and any overflow probe sites that did not fit.
///
/// Returns `true` if at least one site was seeded into `region`.
pub fn seed_probe_sites(region: &mut [u8], carry: &mut Coverage) -> bool {
    if region.len() < CONTROL_LEN
        || u32_at(region, HDR_MAGIC) != MAGIC
        || u32_at(region, HDR_VERSION) != VERSION
    {
        return false;
    }
    let mut seeded = false;
    for site in carry.sites.values_mut() {
        if site.kind & KIND_PROBE == 0 || site.hits == 0 || site.hash == 0 {
            continue;
        }
        let start = first_site(site.hash);
        let mut target = None;
        for i in 0..SITES {
            let off = SITES_OFFSET + ((start + i) % SITES) * SITE_SIZE;
            let have = u64_at(region, off + SITE_HASH);
            if have == 0 || have == site.hash {
                target = Some((off, have == 0));
                break;
            }
        }
        let Some((off, is_new)) = target else {
            // Table full: keep `site.hits` in `carry` so `absorb` still counts it.
            continue;
        };
        if is_new {
            region[off + SITE_HASH..off + SITE_HASH + 8]
                .copy_from_slice(&site.hash.to_le_bytes());
            let (name_off, name_len) = match &site.name {
                Some(name) if !name.is_empty() => {
                    let raw = name.as_bytes();
                    let len = raw.len().min(0xffff);
                    let used = u32_at(region, HDR_NAMES_USED) as usize;
                    if used <= NAMES_LEN && len <= NAMES_LEN - used {
                        region[NAMES_OFFSET + used..NAMES_OFFSET + used + len]
                            .copy_from_slice(&raw[..len]);
                        region[HDR_NAMES_USED..HDR_NAMES_USED + 4]
                            .copy_from_slice(&((used + len) as u32).to_le_bytes());
                        (used as u32, len as u16)
                    } else {
                        (NO_NAME, len as u16)
                    }
                }
                _ => (NO_NAME, 0u16),
            };
            region[off + SITE_NAME_OFF..off + SITE_NAME_OFF + 4]
                .copy_from_slice(&name_off.to_le_bytes());
            region[off + SITE_NAME_LEN..off + SITE_NAME_LEN + 2]
                .copy_from_slice(&name_len.to_le_bytes());
            region[off + SITE_KIND] = KIND_PROBE;
            region[off + SITE_STATE] = STATE_UNDRAWN;
            region[off + SITE_CALLS..off + SITE_CALLS + 8].copy_from_slice(&0u64.to_le_bytes());
            region[off + SITE_HITS..off + SITE_HITS + 8]
                .copy_from_slice(&site.hits.to_le_bytes());
        } else {
            region[off + SITE_KIND] |= KIND_PROBE;
            let prev = u64_at(region, off + SITE_HITS);
            region[off + SITE_HITS..off + SITE_HITS + 8]
                .copy_from_slice(&prev.saturating_add(site.hits).to_le_bytes());
        }
        site.hits = 0;
        seeded = true;
    }
    seeded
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

    /// The coverage region's bytes that hold anything ([`used_len`]), read
    /// straight from guest RAM: no exit, nothing asked of the guest. None on
    /// a machine without one.
    pub fn read_coverage_region(&self) -> anyhow::Result<Option<Vec<u8>>> {
        let Some(info) = self.dev.cov_region else {
            return Ok(None);
        };
        let mut bytes = vec![0u8; CONTROL_LEN.min(info.size as usize)];
        self.dev.ram_read(info.addr, &mut bytes)?;
        if bytes.len() == CONTROL_LEN {
            let used = used_len(&bytes).min(info.size as usize);
            bytes.resize(used, 0);
            self.dev.ram_read(
                info.addr + CONTROL_LEN as u64,
                &mut bytes[CONTROL_LEN..],
            )?;
        }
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

    /// Writes the node's virtual clock into the region's header, which the
    /// SDKs stamp the events they log with. A no-op on a machine without a
    /// region.
    pub fn set_coverage_now(&mut self, now_ns: u64) -> anyhow::Result<()> {
        if self.dev.cov_region.is_none() {
            return Ok(());
        }
        self.write_coverage_region(HDR_NOW_NS, &now_ns.to_le_bytes())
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

        fn site_with_hash(&mut self, hash: u64, name: &str, kind: u8) -> usize {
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

        fn site(&mut self, name: &str, kind: u8) -> usize {
            self.site_with_hash(name_hash(name.as_bytes()), name, kind)
        }

        fn probe_max(&mut self, name: &str, val: u64, now_ns: u64) {
            let off = self.site_with_hash(max_hash(name.as_bytes()), name, KIND_MAX);
            let cur = u64_at(&self.0, off + SITE_HITS);
            let set = self.0[off + SITE_STATE] != 0;
            if !set || val > cur {
                self.0[off + SITE_HITS..off + SITE_HITS + 8].copy_from_slice(&val.to_le_bytes());
                self.0[off + SITE_CALLS..off + SITE_CALLS + 8]
                    .copy_from_slice(&now_ns.to_le_bytes());
                self.0[off + SITE_STATE] = 1;
            }
        }

        fn probe(&mut self, name: &str) {
            let off = self.site(name, KIND_PROBE);
            let hits = u64_at(&self.0, off + SITE_HITS) + 1;
            self.0[off + SITE_HITS..off + SITE_HITS + 8].copy_from_slice(&hits.to_le_bytes());
        }

        fn probe_at(&mut self, name: &str, time_ns: u64) {
            let off = self.site(name, KIND_PROBE);
            let was = u64_at(&self.0, off + SITE_HITS);
            let hits = was + 1;
            self.0[off + SITE_HITS..off + SITE_HITS + 8].copy_from_slice(&hits.to_le_bytes());
            let b = bucket(hits);
            if b != bucket(was) {
                self.event(name_hash(name.as_bytes()), b, time_ns);
            }
        }

        fn set_u32(&mut self, off: usize, v: u32) {
            self.0[off..off + 4].copy_from_slice(&v.to_le_bytes());
        }

        /// Logs probe `hash` entering `bucket` at `time_ns`, as the SDKs do.
        fn event(&mut self, hash: u64, bucket: u8, time_ns: u64) {
            let i = u32_at(&self.0, HDR_EVENTS_USED) as usize;
            self.set_u32(HDR_EVENTS_USED, i as u32 + 1);
            if i < EVENTS {
                let e = EVENTS_OFFSET + i * EVENT_SIZE;
                self.0[e + EV_TIME..e + EV_TIME + 8].copy_from_slice(&time_ns.to_le_bytes());
                self.0[e + EV_BUCKET] = bucket;
                self.0[e + EV_HASH..e + EV_HASH + 8].copy_from_slice(&hash.to_le_bytes());
            }
        }

        /// Claims module `key`'s entry and a run of `len` counters, as the
        /// sanitizer shims do, and returns the run's offset in the region.
        fn module(&mut self, key: u64, len: usize) -> usize {
            let i = (0..MODULES)
                .find(|i| u64_at(&self.0, MODULES_OFFSET + i * MODULE_SIZE) == 0)
                .expect("a free module entry");
            let e = MODULES_OFFSET + i * MODULE_SIZE;
            let used = u32_at(&self.0, HDR_COUNTERS_USED);
            self.set_u32(HDR_COUNTERS_USED, used + len as u32);
            self.0[e..e + 8].copy_from_slice(&key.to_le_bytes());
            self.set_u32(e + MOD_OFFSET, used);
            self.set_u32(e + MOD_LEN, len as u32);
            self.set_u32(e + MOD_STATE, MODULE_READY);
            COUNTERS_OFFSET + used as usize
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
        assert_eq!(cov.edges, BTreeMap::new());
    }

    /// Each module's counters come back under its key, as many as it
    /// claimed, from bytes that end where the claimed counter space does.
    #[test]
    fn parses_each_modules_counters_from_the_used_bytes() {
        let mut g = Guest::booted();
        let a = g.module(0xa, 4096);
        let b = g.module(0xb, 8192);
        g.0[a] = 1;
        g.0[a + 4095] = 255;
        g.0[b + 10] = 7;
        assert_eq!(used_len(&g.0[..CONTROL_LEN]), CONTROL_LEN + 4096 + 8192);
        let cov = Coverage::parse(&g.0[..used_len(&g.0)]).expect("valid region");
        assert_eq!(cov.edges.keys().copied().collect::<Vec<_>>(), [0xa, 0xb]);
        assert_eq!(cov.edges[&0xa].len(), 4096);
        assert_eq!((cov.edges[&0xa][0], cov.edges[&0xa][4095]), (1, 255));
        assert_eq!(cov.edges[&0xb][10], 7);
        assert_eq!(cov.edges_reached(), 3);
    }

    /// A module still being claimed, or that found no room, has no counters
    /// to read.
    #[test]
    fn a_module_not_ready_has_no_counters() {
        let mut g = Guest::booted();
        g.module(0xa, 4096);
        g.set_u32(MODULES_OFFSET + MOD_STATE, MODULE_CLAIMING);
        g.module(0xb, 4096);
        g.set_u32(MODULES_OFFSET + MODULE_SIZE + MOD_STATE, MODULE_NO_ROOM);
        let cov = Coverage::parse(&g.0).expect("valid region");
        assert_eq!(cov.edges, BTreeMap::new());
    }

    /// The log reads back in order; a slot claimed but not yet written is
    /// skipped; a full log counts what it dropped; each probe's first time
    /// in each bucket is the earliest logged.
    #[test]
    fn parses_the_event_log() {
        let mut g = Guest::booted();
        g.event(7, 1, 100);
        g.event(7, 2, 250);
        g.event(9, 1, 260);
        // Claimed, not written.
        g.set_u32(HDR_EVENTS_USED, 4);
        let cov = Coverage::parse(&g.0).expect("valid region");
        assert_eq!(
            cov.events,
            [
                Event { hash: 7, bucket: 1, time_ns: 100 },
                Event { hash: 7, bucket: 2, time_ns: 250 },
                Event { hash: 9, bucket: 1, time_ns: 260 },
            ]
        );
        assert_eq!(cov.stats.events_dropped, 0);
        assert_eq!(
            cov.first_crossings(),
            BTreeMap::from([((7, 1), 100), ((7, 2), 250), ((9, 1), 260)])
        );
        g.set_u32(HDR_EVENTS_USED, EVENTS as u32 + 5);
        assert_eq!(Coverage::parse(&g.0).expect("valid region").stats.events_dropped, 5);
    }

    /// An earlier boot's events come first, and a crossing logged in both
    /// boots counts from the earlier.
    #[test]
    fn absorbing_keeps_the_earlier_boots_events() {
        let mut before = Guest::booted();
        before.event(7, 1, 100);
        let mut after = Guest::booted();
        after.event(7, 1, 900);
        after.event(8, 1, 950);
        let mut cov = Coverage::parse(&after.0).expect("valid region");
        cov.absorb(&Coverage::parse(&before.0).expect("valid region"));
        assert_eq!(cov.events[0].time_ns, 100);
        assert_eq!(cov.first_crossings()[&(7, 1)], 100);
        assert_eq!(cov.first_crossings()[&(8, 1)], 950);
    }

    #[test]
    fn buckets_are_afls() {
        let got: Vec<u8> = [0u64, 1, 2, 3, 4, 7, 8, 15, 16, 31, 32, 127, 128, 255, 1 << 40]
            .iter()
            .map(|&c| bucket(c))
            .collect();
        assert_eq!(got, [0, 1, 2, 4, 8, 8, 16, 16, 32, 32, 64, 64, 128, 128, 128]);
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
        let x = before.module(0xa, 4096);
        before.0[x] = 200;
        before.0[x + 1] = 3;
        let y = after.module(0xa, 4096);
        after.0[y] = 100;
        let z = after.module(0xb, 4096);
        after.0[z] = 9;
        let mut cov = Coverage::parse(&after.0).expect("valid region");
        cov.absorb(&Coverage::parse(&before.0).expect("valid region"));
        assert_eq!(cov.probes(), BTreeMap::from([("p".to_string(), 300)]));
        assert_eq!(&cov.edges[&0xa][..2], [255, 3]);
        assert_eq!(cov.edges[&0xb][0], 9);
    }

    #[test]
    fn site_offset_finds_the_entry_to_force() {
        let mut g = Guest::booted();
        let off = g.site("slow-commit", KIND_BUGGIFY);
        assert_eq!(site_offset(&g.0, name_hash(b"slow-commit")), Some(off));
        assert_eq!(site_offset(&g.0, name_hash(b"never-seen")), None);
    }

    #[test]
    fn drawn_buggify_state_offsets_lists_only_drawn_buggify_sites() {
        let mut g = Guest::booted();
        let p = g.site("probe-only", KIND_PROBE);
        g.0[p + SITE_STATE] = STATE_ACTIVE;
        let undrawn = g.site("buggify-undrawn", KIND_BUGGIFY);
        g.0[undrawn + SITE_STATE] = STATE_UNDRAWN;
        let active = g.site("buggify-active", KIND_BUGGIFY);
        g.0[active + SITE_STATE] = STATE_ACTIVE;
        let inactive = g.site("buggify-inactive", KIND_BUGGIFY);
        g.0[inactive + SITE_STATE] = STATE_INACTIVE;
        let mut offs = drawn_buggify_state_offsets(&g.0);
        offs.sort_unstable();
        let mut expect = vec![active + SITE_STATE, inactive + SITE_STATE];
        expect.sort_unstable();
        assert_eq!(offs, expect);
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
        assert_eq!(max_hash(b"a"), 0xaf63_dc4c_8601_ec8c ^ MAX_HASH_SALT);
    }

    #[test]
    fn max_probes_parse_separate_from_probes_and_absorb_takes_peak() {
        let mut before = Guest::booted();
        before.probe("lag");
        before.probe_max("lag", 0, 100);
        before.probe_max("lag", 12, 200);
        before.probe_max("lag", 5, 300);
        before.probe_max("zero-only", 0, 150);

        let mut after = Guest::booted();
        after.probe_max("lag", 12, 900);
        after.probe_max("other", 40, 950);

        let mut cov = Coverage::parse(&after.0).expect("valid region");
        cov.absorb(&Coverage::parse(&before.0).expect("valid region"));
        assert_eq!(cov.probes(), BTreeMap::from([("lag".to_string(), 1)]));
        assert_eq!(
            cov.max_probes(),
            BTreeMap::from([
                ("lag".to_string(), 12),
                ("other".to_string(), 40),
                ("zero-only".to_string(), 0),
            ])
        );
        // Tie keeps the earlier timestamp (200 vs 900).
        let lag_site = &cov.sites[&max_hash(b"lag")];
        assert_eq!((lag_site.hits, lag_site.calls), (12, 200));
    }

    #[test]
    fn absorb_synthesizes_cumulative_bucket_crossings_across_reboots() {
        let h = name_hash(b"p");
        let mut boot1 = Guest::booted();
        boot1.probe("p");
        boot1.event(h, bucket(1), 100);
        boot1.probe("p");
        boot1.event(h, bucket(2), 200);

        let mut boot2 = Guest::booted();
        boot2.probe("p");
        boot2.event(h, bucket(1), 500);
        boot2.probe("p");
        boot2.event(h, bucket(2), 700);

        let cov1 = Coverage::parse(&boot1.0).expect("valid boot1");
        let mut cov2 = Coverage::parse(&boot2.0).expect("valid boot2");
        cov2.absorb(&cov1);

        assert_eq!(cov2.probes(), BTreeMap::from([("p".to_string(), 4)]));
        let crossings = cov2.first_crossings();
        assert_eq!(crossings.get(&(h, bucket(1))), Some(&100));
        assert_eq!(crossings.get(&(h, bucket(2))), Some(&200));
        assert_eq!(crossings.get(&(h, bucket(3))), Some(&500));
        assert_eq!(crossings.get(&(h, bucket(4))), Some(&700));
    }

    /// Finding #1358: seeding boot 1's probe sites into boot 2's coverage
    /// region makes boot 2's guest increments cross interior cumulative
    /// buckets (3 hits in boot 1 + 5 hits in boot 2 = 8 hits) at their exact
    /// slice timestamps without double-counting hits or leaking BUGGIFY state.
    #[test]
    fn seed_probe_sites_preserves_exact_interior_bucket_timestamps_across_reboot() {
        let h = name_hash(b"p");
        let mut boot1 = Guest::booted();
        boot1.probe_at("p", 100);
        boot1.probe_at("p", 200);
        boot1.probe_at("p", 300);
        // Also draw a BUGGIFY site on boot 1 and record an edge counter.
        let b_off = boot1.site("b-site", KIND_BUGGIFY);
        boot1.0[b_off + SITE_STATE] = STATE_ACTIVE;
        let m_off = boot1.module(0x77, 4096);
        boot1.0[m_off] = 5;

        let mut carry = Coverage::parse(&boot1.0).expect("valid boot1");
        let mut boot2 = Guest::booted();
        assert!(seed_probe_sites(&mut boot2.0, &mut carry));

        // Carry's seeded probe hits are zeroed so absorb never double-counts,
        // while its events, edges, and BUGGIFY site remain intact.
        assert_eq!(carry.sites[&h].hits, 0);
        assert_eq!(carry.events.len(), 3);
        assert_eq!(carry.edges[&0x77][0], 5);
        assert_eq!(carry.buggify_sites().get("b-site"), Some(&true));

        // Boot 2's live region has only the seeded probe, not boot 1's BUGGIFY site.
        let live_before = Coverage::parse(&boot2.0).expect("valid boot2");
        assert_eq!(live_before.probes(), BTreeMap::from([("p".to_string(), 3)]));
        assert_eq!(live_before.buggify_sites(), BTreeMap::new());

        // Boot 2 supplies 5 more hits at distinct timestamps: hit 1 enters
        // bucket 4..=7 (bit 8) at 1000, hit 5 enters bucket 8..=15 (bit 16) at 1400.
        for (idx, ts) in [1000u64, 1100, 1200, 1300, 1400].into_iter().enumerate() {
            boot2.probe_at("p", ts);
            let live_now = Coverage::parse(&boot2.0).expect("valid boot2");
            assert_eq!(live_now.probes()["p"], 3 + idx as u64 + 1);
        }

        let mut total = Coverage::parse(&boot2.0).expect("valid boot2");
        total.absorb(&carry);
        assert_eq!(total.probes(), BTreeMap::from([("p".to_string(), 8)]));
        assert_eq!(total.edges[&0x77][0], 5);
        let crossings = total.first_crossings();
        assert_eq!(crossings.get(&(h, bucket(1))), Some(&100));
        assert_eq!(crossings.get(&(h, bucket(2))), Some(&200));
        assert_eq!(crossings.get(&(h, bucket(3))), Some(&300));
        assert_eq!(crossings.get(&(h, bucket(4))), Some(&1000));
        assert_eq!(crossings.get(&(h, bucket(8))), Some(&1400));
    }

    #[test]
    fn seed_probe_sites_keeps_overflow_hits_in_carry_when_table_full() {
        let mut boot2 = Guest::booted();
        for i in 0..SITES {
            boot2.site(&format!("pre-{i}"), KIND_PROBE);
        }
        let h = name_hash(b"overflow-probe");
        let mut carry = Coverage::default();
        carry.sites.insert(
            h,
            Site {
                hash: h,
                name: Some("overflow-probe".into()),
                kind: KIND_PROBE,
                state: STATE_UNDRAWN,
                calls: 0,
                hits: 7,
            },
        );
        assert!(!seed_probe_sites(&mut boot2.0, &mut carry));
        assert_eq!(
            carry.sites[&h].hits, 7,
            "unseeded overflow probe hits must stay in carry for absorb"
        );
        let mut merged = Coverage::parse(&boot2.0).expect("valid boot2");
        merged.absorb(&carry);
        assert_eq!(merged.probes().get("overflow-probe"), Some(&7));
    }
}
