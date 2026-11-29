// SPDX-License-Identifier: MIT
//! Probes and BUGGIFY: plain stores into the coverage region,
//! `/dev/rewind-cov`, which cost no exit at all, so they can go in hot
//! loops. Its layout is in crates/rewind-vmm/src/coverage.rs, which the
//! monitor reads it with; the numbers here must agree with it.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicPtr, AtomicU8, AtomicU32, AtomicU64, Ordering};

const DEVICE: &str = "/dev/rewind-cov";
#[cfg_attr(not(feature = "sancov"), allow(dead_code))]
const SIZE: usize = 4 << 20;
/// The header, the tables, the heap and the event log, which probes and
/// BUGGIFY map.
const CONTROL_LEN: usize = 0x28000;
const MAGIC: u32 = u32::from_le_bytes(*b"RCOV");
const VERSION: u32 = 3;
const BUGGIFY_ENABLED: usize = 8;
const BUGGIFY_ACTIVATE_PPM: usize = 12;
const BUGGIFY_FIRE_PPM: usize = 16;
const BUGGIFY_SEED: usize = 24;
const NAMES_USED: usize = 32;
const SITES_FULL: usize = 36;
const NAMES_FULL: usize = 40;
#[cfg_attr(not(feature = "sancov"), allow(dead_code))]
const SANCOV_MODULES: usize = 44;
#[cfg_attr(not(feature = "sancov"), allow(dead_code))]
const SANCOV_PARTIAL: usize = 48;
#[cfg_attr(not(feature = "sancov"), allow(dead_code))]
const SANCOV_LOST: usize = 56;
#[cfg_attr(not(feature = "sancov"), allow(dead_code))]
const COUNTERS_USED: usize = 64;
#[cfg_attr(not(feature = "sancov"), allow(dead_code))]
const MODULES_FULL: usize = 68;
#[cfg_attr(not(feature = "sancov"), allow(dead_code))]
const MODULES_OFFSET: usize = 0x800;
#[cfg_attr(not(feature = "sancov"), allow(dead_code))]
const MODULE_SIZE: usize = 32;
#[cfg_attr(not(feature = "sancov"), allow(dead_code))]
const MODULES: usize = 64;
#[cfg_attr(not(feature = "sancov"), allow(dead_code))]
const MOD_OFFSET: usize = 8;
#[cfg_attr(not(feature = "sancov"), allow(dead_code))]
const MOD_LEN: usize = 12;
#[cfg_attr(not(feature = "sancov"), allow(dead_code))]
const MOD_STATE: usize = 16;
#[cfg_attr(not(feature = "sancov"), allow(dead_code))]
const MODULE_CLAIMING: u32 = 0;
#[cfg_attr(not(feature = "sancov"), allow(dead_code))]
const MODULE_READY: u32 = 1;
#[cfg_attr(not(feature = "sancov"), allow(dead_code))]
const MODULE_NO_ROOM: u32 = 2;
const NOW_NS: usize = 72;
const EVENTS_USED: usize = 80;
const EVENTS_OFFSET: usize = 0x10000;
const EVENT_SIZE: usize = 24;
const EVENTS: u32 = 4096;
const EV_HASH: usize = 0;
const EV_TIME: usize = 8;
const EV_BUCKET: usize = 16;
const SITES_OFFSET: usize = 0x1000;
const SITE_SIZE: usize = 32;
const SITES: usize = 1024;
const NAMES_OFFSET: usize = 0x9000;
const NAMES_LEN: usize = 0x7000;
#[cfg_attr(not(feature = "sancov"), allow(dead_code))]
const COUNTERS_OFFSET: usize = CONTROL_LEN;
#[cfg_attr(not(feature = "sancov"), allow(dead_code))]
const COUNTERS_LEN: usize = SIZE - CONTROL_LEN;
const SITE_NAME_OFF: usize = 8;
const SITE_NAME_LEN: usize = 12;
const SITE_KIND: usize = 14;
const SITE_STATE: usize = 15;
const SITE_CALLS: usize = 16;
const SITE_HITS: usize = 24;
/// A site's kind, as its table entry and its `rewind_sites` record say.
pub const KIND_PROBE: u8 = 1;
pub const KIND_BUGGIFY: u8 = 2;
const STATE_UNDRAWN: u8 = 0;
const STATE_INACTIVE: u8 = 1;
const STATE_ACTIVE: u8 = 2;
const NO_NAME: u32 = u32::MAX;

/// A site's name hash: 64-bit FNV-1a, with 0 moved to 1. A `const fn`, so
/// the macros hash at compile time.
pub const fn name_hash(name: &str) -> u64 {
    let b = name.as_bytes();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut i = 0;
    while i < b.len() {
        h ^= b[i] as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
        i += 1;
    }
    if h == 0 { 1 } else { h }
}

/// `p` (0 to 1) of the calls in parts per million, or None (the host's
/// default chance) for a negative `p`, as the C SDK takes it.
pub fn chance_ppm(p: f64) -> Option<u32> {
    (p >= 0.0).then(|| (p.min(1.0) * 1_000_000.0 + 0.5) as u32)
}

/// A site's record in the binary's `rewind_sites` section: its kind, its
/// name and a NUL, so a host can list every site a program has from the
/// binary alone.
pub const fn site_record<const N: usize>(kind: u8, name: &str) -> [u8; N] {
    let b = name.as_bytes();
    assert!(
        N == b.len() + 2,
        "a site record is its kind, its name and a NUL"
    );
    let mut out = [0u8; N];
    out[0] = kind;
    let mut i = 0;
    while i < b.len() {
        out[i + 1] = b[i];
        i += 1;
    }
    out
}

/// AFL's bucket of a hit count, one bit each: 1, 2, 3, 4-7, 8-15, 16-31,
/// 32-127 and 128 or more; 0 for none.
const fn bucket(count: u64) -> u8 {
    match count {
        0 => 0,
        1 => 1,
        2 => 2,
        3 => 4,
        4..=7 => 8,
        8..=15 => 16,
        16..=31 => 32,
        32..=127 => 64,
        _ => 128,
    }
}

const fn draw(seed: u64, hash: u64, call: u64) -> u64 {
    let mut z = seed ^ hash ^ call.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

#[cfg(target_os = "linux")]
mod sys {
    use std::ffi::{c_int, c_long, c_void};

    pub const PROT_READ: c_int = 1;
    pub const PROT_WRITE: c_int = 2;
    pub const MAP_SHARED: c_int = 1;
    #[cfg_attr(not(feature = "sancov"), allow(dead_code))]
    pub const MAP_FIXED: c_int = 0x10;
    #[cfg_attr(not(feature = "sancov"), allow(dead_code))]
    pub const SC_PAGESIZE: c_int = 30;
    #[cfg_attr(not(feature = "sancov"), allow(dead_code))]
    pub const SEEK_SET: i16 = 0;
    #[cfg_attr(not(feature = "sancov"), allow(dead_code))]
    pub const F_WRLCK: i16 = 1;
    #[cfg_attr(not(feature = "sancov"), allow(dead_code))]
    pub const F_UNLCK: i16 = 2;
    #[cfg_attr(not(feature = "sancov"), allow(dead_code))]
    pub const F_SETLK: c_int = 6;
    #[cfg_attr(not(feature = "sancov"), allow(dead_code))]
    pub const F_SETLKW: c_int = 7;

    #[cfg_attr(not(feature = "sancov"), allow(dead_code))]
    #[repr(C)]
    pub struct Flock {
        pub l_type: i16,
        pub l_whence: i16,
        pub l_start: i64,
        pub l_len: i64,
        pub l_pid: i32,
    }

    unsafe extern "C" {
        pub fn mmap(
            addr: *mut c_void,
            len: usize,
            prot: c_int,
            flags: c_int,
            fd: c_int,
            off: i64,
        ) -> *mut c_void;
        #[cfg_attr(not(feature = "sancov"), allow(dead_code))]
        pub fn sysconf(name: c_int) -> c_long;
        #[cfg_attr(not(feature = "sancov"), allow(dead_code))]
        pub fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    }

    pub fn failed(p: *mut c_void) -> bool {
        p as isize == -1
    }
}

/// The mapped region; None outside Rewind.
#[derive(Clone, Copy)]
struct Region(*mut u8);

// SAFETY: the region is shared memory every access to which is atomic.
unsafe impl Send for Region {}
unsafe impl Sync for Region {}

impl Region {
    fn at<T>(self, off: usize) -> &'static T {
        // SAFETY: `off` is inside the control's mapping and aligned for `T`,
        // which the layout's offsets are; the mapping lives as long as the
        // process.
        unsafe { &*self.0.add(off).cast::<T>() }
    }

    fn u32(self, off: usize) -> &'static AtomicU32 {
        self.at(off)
    }

    fn u64(self, off: usize) -> &'static AtomicU64 {
        self.at(off)
    }

    fn u8(self, off: usize) -> &'static AtomicU8 {
        self.at(off)
    }
}

#[cfg(target_os = "linux")]
fn map_region() -> Option<Region> {
    use std::os::fd::AsRawFd;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(DEVICE)
        .ok()?;
    // SAFETY: a fresh shared mapping of the device, which aliases nothing
    // in this process.
    let p = unsafe {
        sys::mmap(
            std::ptr::null_mut(),
            CONTROL_LEN,
            sys::PROT_READ | sys::PROT_WRITE,
            sys::MAP_SHARED,
            file.as_raw_fd(),
            0,
        )
    };
    if sys::failed(p) {
        return None;
    }
    let region = Region(p.cast());
    (region.u32(0).load(Ordering::Acquire) == MAGIC
        && region.u32(4).load(Ordering::Acquire) == VERSION)
        .then_some(region)
}

#[cfg(not(target_os = "linux"))]
fn map_region() -> Option<Region> {
    None
}

fn region() -> Option<Region> {
    static REGION: OnceLock<Option<Region>> = OnceLock::new();
    *REGION.get_or_init(map_region)
}

/// A call site: its name, hash and kind, and its table entry once looked
/// up. A null pointer means not looked up yet, and a pointer to the region
/// itself that the table had no room.
pub struct Site {
    name: &'static str,
    hash: u64,
    kind: u8,
    entry: AtomicPtr<u8>,
}

impl Site {
    pub const fn new(name: &'static str, kind: u8) -> Site {
        Site {
            name,
            hash: name_hash(name),
            kind,
            entry: AtomicPtr::new(std::ptr::null_mut()),
        }
    }

    fn entry(&self, r: Region) -> Option<usize> {
        let mut e = self.entry.load(Ordering::Acquire);
        if e.is_null() {
            e = find(r, self.hash, self.name, self.kind).map_or(r.0, |off| {
                // SAFETY: an offset inside the mapping.
                unsafe { r.0.add(off) }
            });
            self.entry.store(e, Ordering::Release);
        }
        (e != r.0).then(|| e as usize - r.0 as usize)
    }

    /// Counts a hit of this probe, on its site's exact count, and logs an
    /// event when the count enters a new bucket.
    pub fn probe(&self) {
        let Some(r) = region() else {
            return;
        };
        let Some(e) = self.entry(r) else {
            return;
        };
        let was = r.u64(e + SITE_HITS).fetch_add(1, Ordering::Relaxed);
        let b = bucket(was + 1);
        if b != bucket(was) {
            log_event(r, self.hash, b);
        }
    }

    /// Whether this BUGGIFY site fires on this call: on `ppm` parts per
    /// million of its calls, or the host's default chance when None.
    pub fn buggify(&self, ppm: Option<u32>) -> bool {
        let Some(r) = region() else {
            return false;
        };
        if r.u32(BUGGIFY_ENABLED).load(Ordering::Acquire) == 0 {
            return false;
        }
        let Some(e) = self.entry(r) else {
            return false;
        };
        let seed = r.u64(BUGGIFY_SEED).load(Ordering::Relaxed);
        let state = r.u8(e + SITE_STATE);
        let mut s = state.load(Ordering::Acquire);
        if s == STATE_UNDRAWN {
            let activate = r.u32(BUGGIFY_ACTIVATE_PPM).load(Ordering::Relaxed);
            let drawn = if draw(seed, self.hash, 0) % 1_000_000 < u64::from(activate) {
                STATE_ACTIVE
            } else {
                STATE_INACTIVE
            };
            s = match state.compare_exchange(
                STATE_UNDRAWN,
                drawn,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => drawn,
                Err(now) => now,
            };
        }
        if s != STATE_ACTIVE {
            return false;
        }
        let call = r.u64(e + SITE_CALLS).fetch_add(1, Ordering::Relaxed) + 1;
        let ppm = ppm.unwrap_or_else(|| r.u32(BUGGIFY_FIRE_PPM).load(Ordering::Relaxed));
        draw(seed, self.hash, call) % 1_000_000 < u64::from(ppm)
    }
}

/// Logs probe `hash` entering `bucket` at the time the monitor last wrote:
/// claims a slot, writes the time and the bucket, and the hash last, which
/// marks the slot filled. A full log takes nothing; its count says so.
fn log_event(r: Region, hash: u64, bucket: u8) {
    let i = r.u32(EVENTS_USED).fetch_add(1, Ordering::Relaxed);
    if i >= EVENTS {
        return;
    }
    let e = EVENTS_OFFSET + i as usize * EVENT_SIZE;
    let now = r.u64(NOW_NS).load(Ordering::Relaxed);
    r.u64(e + EV_TIME).store(now, Ordering::Relaxed);
    r.u8(e + EV_BUCKET).store(bucket, Ordering::Relaxed);
    r.u64(e + EV_HASH).store(hash, Ordering::Release);
}

/// The offset of the table entry for `hash`, made if new and marked as of
/// `kind`; None when the table is full.
fn find(r: Region, hash: u64, name: &str, kind: u8) -> Option<usize> {
    let start = (hash as usize) % SITES;
    for i in 0..SITES {
        let e = SITES_OFFSET + ((start + i) % SITES) * SITE_SIZE;
        let slot = r.u64(e);
        let mut h = slot.load(Ordering::Acquire);
        if h == 0 {
            match slot.compare_exchange(0, hash, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => store_name(r, e, name),
                Err(now) => h = now,
            }
        }
        if h == 0 || h == hash {
            r.u8(e + SITE_KIND).fetch_or(kind, Ordering::Relaxed);
            return Some(e);
        }
    }
    r.u32(SITES_FULL).fetch_add(1, Ordering::Relaxed);
    None
}

fn store_name(r: Region, e: usize, name: &str) {
    let len = name.len().min(0xffff);
    let at = r.u32(NAMES_USED).fetch_add(len as u32, Ordering::Relaxed) as usize;
    let off = if at <= NAMES_LEN && len <= NAMES_LEN - at {
        for (i, b) in name.as_bytes()[..len].iter().enumerate() {
            r.u8(NAMES_OFFSET + at + i).store(*b, Ordering::Relaxed);
        }
        at as u32
    } else {
        r.u32(NAMES_FULL).fetch_add(1, Ordering::Relaxed);
        NO_NAME
    };
    let len16 = len as u16;
    r.u8(e + SITE_NAME_LEN)
        .store(len16 as u8, Ordering::Relaxed);
    r.u8(e + SITE_NAME_LEN + 1)
        .store((len16 >> 8) as u8, Ordering::Relaxed);
    r.u32(e + SITE_NAME_OFF).store(off, Ordering::Release);
}

/// `probe!("id")`: counts a hit of the probe named `id`, a string literal.
/// No exit.
#[macro_export]
macro_rules! probe {
    ($id:literal $(,)?) => {{
        #[cfg_attr(not(target_vendor = "apple"), unsafe(link_section = "rewind_sites"))]
        #[cfg_attr(target_vendor = "apple", unsafe(link_section = "__DATA,rewind_sites"))]
        #[used]
        static RECORD: [u8; $id.len() + 2] = $crate::cov::site_record($crate::cov::KIND_PROBE, $id);
        static SITE: $crate::cov::Site = $crate::cov::Site::new($id, $crate::cov::KIND_PROBE);
        // Referenced, so a linker that drops unreferenced sections keeps it.
        ::core::hint::black_box(&RECORD);
        SITE.probe()
    }};
}

/// `buggify!("id")` or `buggify!("id", p)`: whether the BUGGIFY site named
/// `id` fires here, with the host's default chance or on `p` (0 to 1) of
/// its calls (the default for a negative `p`). False unless the exploring host turned BUGGIFY on. No exit.
#[macro_export]
macro_rules! buggify {
    ($id:literal $(,)?) => {{
        #[cfg_attr(not(target_vendor = "apple"), unsafe(link_section = "rewind_sites"))]
        #[cfg_attr(target_vendor = "apple", unsafe(link_section = "__DATA,rewind_sites"))]
        #[used]
        static RECORD: [u8; $id.len() + 2] =
            $crate::cov::site_record($crate::cov::KIND_BUGGIFY, $id);
        static SITE: $crate::cov::Site = $crate::cov::Site::new($id, $crate::cov::KIND_BUGGIFY);
        // Referenced, so a linker that drops unreferenced sections keeps it.
        ::core::hint::black_box(&RECORD);
        SITE.buggify(::std::option::Option::None)
    }};
    ($id:literal, $p:expr $(,)?) => {{
        #[cfg_attr(not(target_vendor = "apple"), unsafe(link_section = "rewind_sites"))]
        #[cfg_attr(target_vendor = "apple", unsafe(link_section = "__DATA,rewind_sites"))]
        #[used]
        static RECORD: [u8; $id.len() + 2] =
            $crate::cov::site_record($crate::cov::KIND_BUGGIFY, $id);
        static SITE: $crate::cov::Site = $crate::cov::Site::new($id, $crate::cov::KIND_BUGGIFY);
        // Referenced, so a linker that drops unreferenced sections keeps it.
        ::core::hint::black_box(&RECORD);
        SITE.buggify($crate::cov::chance_ppm($p))
    }};
}

/// Sanitizer coverage into the counter map, with the `sancov` feature: a
/// program built with rustc's inline 8-bit edge counters
/// (`-Cpasses=sancov-module -Cllvm-args=-sanitizer-coverage-level=3
/// -Cllvm-args=-sanitizer-coverage-inline-8bit-counters
/// -Cllvm-args=-sanitizer-coverage-pc-table`, and
/// `-Clink-arg=-Wl,-T,sdk/c/rewind-cov.ld`) counts every edge in the region,
/// as sdk/c/rewind-cov.c does for C.
#[cfg(all(feature = "sancov", target_os = "linux"))]
mod sancov {
    use super::*;

    /// # Safety
    ///
    /// Called by the compiler's start-up code with the bounds of the
    /// binary's counter section, nothing else.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn __sanitizer_cov_8bit_counters_init(start: *mut u8, stop: *mut u8) {
        map_section(start, stop);
    }

    /// # Safety
    ///
    /// As `__sanitizer_cov_8bit_counters_init`, for
    /// `-sanitizer-coverage-inline-bool-flag`'s flags, which never wrap.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn __sanitizer_cov_bool_flag_init(start: *mut bool, stop: *mut bool) {
        map_section(start.cast(), stop.cast());
    }

    /// The key of the `n`th counter section of `len` bytes this process
    /// maps: the program's path, the length and `n`, hashed, as the C shim
    /// (sdk/c/rewind-cov.c) makes it.
    fn module_key(len: u64, n: u64) -> u64 {
        let path = std::fs::read_link("/proc/self/exe").unwrap_or_default();
        let path = path.as_os_str().as_encoded_bytes();
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in path {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        let key = draw(if h == 0 { 1 } else { h }, len, n);
        if key == 0 { 1 } else { key }
    }

    /// Serializes module table claims across processes with a POSIX write lock
    /// on byte 1 of `/dev/rewind-cov` (distinct from byte 0 site locks). The
    /// kernel releases the lock automatically if a claimant dies mid-claim.
    fn module_lock(fd: std::ffi::c_int, l_type: i16) -> bool {
        let fl = sys::Flock {
            l_type,
            l_whence: sys::SEEK_SET,
            l_start: 1,
            l_len: 1,
            l_pid: 0,
        };
        let cmd = if l_type == sys::F_UNLCK {
            sys::F_SETLK
        } else {
            sys::F_SETLKW
        };
        loop {
            // SAFETY: `fl` is a valid `struct flock` for `F_SETLK`/`F_SETLKW`.
            let rc = unsafe { sys::fcntl(fd, cmd, &fl) };
            if rc == 0 {
                return true;
            }
            if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                return false;
            }
        }
    }

    fn finish_claim(r: Region, e: usize, len: u32) {
        let off = r.u32(COUNTERS_USED).fetch_add(len, Ordering::Relaxed);
        let fits = (off as usize) <= COUNTERS_LEN && len as usize <= COUNTERS_LEN - off as usize;
        if !fits {
            r.u32(MODULES_FULL).fetch_add(1, Ordering::Relaxed);
        }
        r.u32(e + MOD_OFFSET).store(off, Ordering::Relaxed);
        r.u32(e + MOD_LEN).store(len, Ordering::Relaxed);
        r.u32(e + MOD_STATE).store(
            if fits { MODULE_READY } else { MODULE_NO_ROOM },
            Ordering::Release,
        );
    }

    /// The offset of module `key`'s entry, claimed with a run of `len`
    /// counters if new. Serialized by an intra-process mutex plus a
    /// kernel-auto-released POSIX byte-1 write lock on `fd`; if a prior
    /// claimant died leaving `MODULE_CLAIMING`, recovers the slot cleanly
    /// without spinning.
    pub(super) fn module(
        r: Region,
        fd: std::ffi::c_int,
        key: u64,
        len: u32,
    ) -> Option<usize> {
        use std::sync::Mutex;
        static MODULE_LOCK: Mutex<()> = Mutex::new(());
        let _guard = MODULE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !module_lock(fd, sys::F_WRLCK) {
            return None;
        }
        let mut found = None;
        for i in 0..MODULES {
            let e = MODULES_OFFSET + i * MODULE_SIZE;
            let slot = r.u64(e);
            let have = slot.load(Ordering::Acquire);
            if have == 0 {
                slot.store(key, Ordering::Relaxed);
                finish_claim(r, e, len);
                found = Some(e);
                break;
            }
            if have == key {
                if r.u32(e + MOD_STATE).load(Ordering::Acquire) == MODULE_CLAIMING {
                    finish_claim(r, e, len);
                }
                found = Some(e);
                break;
            }
        }
        if found.is_none() {
            r.u32(MODULES_FULL).fetch_add(1, Ordering::Relaxed);
        }
        let _ = module_lock(fd, sys::F_UNLCK);
        found
    }

    /// Maps a run of the counter space over the bytes `[start, stop)` of
    /// a counter section, as sdk/c/rewind-cov.c does.
    fn map_section(start: *mut u8, stop: *mut u8) {
        use std::os::fd::AsRawFd;
        use std::sync::Mutex;
        // The sections mapped already: a section's constructor may run more
        // than once.
        static MAPPED: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        if start >= stop {
            return;
        }
        let Some(r) = region() else {
            return;
        };
        let n = {
            let mut mapped = MAPPED.lock().unwrap_or_else(|e| e.into_inner());
            if mapped.contains(&(start as usize)) || mapped.len() == MODULES {
                return;
            }
            mapped.push(start as usize);
            mapped.len() as u64 - 1
        };
        r.u32(SANCOV_MODULES).fetch_add(1, Ordering::Relaxed);
        // SAFETY: sysconf has no preconditions.
        let page = unsafe { sys::sysconf(sys::SC_PAGESIZE) } as usize;
        let (start, stop) = (start as usize, stop as usize);
        let first = start.next_multiple_of(page);
        let last = stop & !(page - 1);
        let mut lost = (stop - start) as u64;
        if first < last {
            lost = ((first - start) + (stop - last)) as u64;
            let len = (last - first) as u32;
            let mapped = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(DEVICE)
                .ok()
                .is_some_and(|file| {
                    let fd = file.as_raw_fd();
                    module(r, fd, module_key(u64::from(len), n), len).is_some_and(|e| {
                        if r.u32(e + MOD_STATE).load(Ordering::Acquire) != MODULE_READY
                            || r.u32(e + MOD_LEN).load(Ordering::Relaxed) != len
                        {
                            return false;
                        }
                        let off = r.u32(e + MOD_OFFSET).load(Ordering::Relaxed) as usize;
                        // SAFETY: the pages hold only the counters, which the
                        // compiler reads and writes through this address alone.
                        let p = unsafe {
                            sys::mmap(
                                first as *mut _,
                                len as usize,
                                sys::PROT_READ | sys::PROT_WRITE,
                                sys::MAP_SHARED | sys::MAP_FIXED,
                                fd,
                                (COUNTERS_OFFSET + off) as i64,
                            )
                        };
                        !sys::failed(p)
                    })
                });
            if !mapped {
                lost = (stop - start) as u64;
            }
        }
        if lost > 0 {
            r.u32(SANCOV_PARTIAL).fetch_add(1, Ordering::Relaxed);
            r.u64(SANCOV_LOST).fetch_add(lost, Ordering::Relaxed);
        }
    }

    /// The pc-table stays in the binary, for naming edges offline.
    #[unsafe(no_mangle)]
    pub extern "C" fn __sanitizer_cov_pcs_init(_beg: *const usize, _end: *const usize) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The hash and the draw are the monitor's
    /// (crates/rewind-vmm/src/coverage.rs pins the same values).
    #[test]
    fn hash_matches_the_monitor() {
        assert_eq!(name_hash(""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(name_hash("a"), 0xaf63_dc4c_8601_ec8c);
    }

    #[test]
    fn a_site_record_is_kind_name_nul() {
        let r: [u8; 5] = site_record(KIND_PROBE, "abc");
        assert_eq!(r, [1, b'a', b'b', b'c', 0]);
    }

    /// Outside Rewind every call does nothing.
    #[test]
    fn outside_rewind_nothing_fires() {
        crate::probe!("unit-test-probe");
        assert!(!crate::buggify!("unit-test-site"));
        assert!(!crate::buggify!("unit-test-site-p", 1.0));
    }

    /// Finding #1363: a pre-populated `MODULE_CLAIMING` slot left behind by a
    /// dead claimant must be recovered cleanly under the byte-1 POSIX lock
    /// instead of spinning forever.
    #[cfg(all(feature = "sancov", target_os = "linux"))]
    #[test]
    fn abandoned_module_claim_is_recovered_without_hanging() {
        use std::os::fd::AsRawFd;

        let path = std::env::temp_dir().join(format!(
            "rewind-sdk-modclaim-{}.bin",
            std::process::id()
        ));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .expect("create temp coverage file");
        file.set_len(CONTROL_LEN as u64).expect("size temp file");
        let p = unsafe {
            sys::mmap(
                std::ptr::null_mut(),
                CONTROL_LEN,
                sys::PROT_READ | sys::PROT_WRITE,
                sys::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        assert!(!sys::failed(p), "mmap temp file failed");
        let r = Region(p.cast());
        r.u32(0).store(MAGIC, Ordering::Release);
        r.u32(4).store(VERSION, Ordering::Release);

        // Pre-populate slot 0 as an abandoned MODULE_CLAIMING entry.
        let key = 0x1234_5678_9abc_def0;
        r.u64(MODULES_OFFSET).store(key, Ordering::Release);
        r.u32(MODULES_OFFSET + MOD_STATE)
            .store(MODULE_CLAIMING, Ordering::Release);

        let e = sancov::module(r, file.as_raw_fd(), key, 4096)
            .expect("must recover abandoned slot without hanging");
        assert_eq!(e, MODULES_OFFSET);
        assert_eq!(r.u32(e + MOD_STATE).load(Ordering::Acquire), MODULE_READY);
        assert_eq!(r.u32(e + MOD_LEN).load(Ordering::Acquire), 4096);
        assert_eq!(r.u32(e + MOD_OFFSET).load(Ordering::Acquire), 0);
        assert_eq!(r.u32(COUNTERS_USED).load(Ordering::Acquire), 4096);

        // Second lookup reuses the READY entry without allocating again.
        let e2 = sancov::module(r, file.as_raw_fd(), key, 4096).expect("reuse slot");
        assert_eq!(e2, MODULES_OFFSET);
        assert_eq!(r.u32(COUNTERS_USED).load(Ordering::Acquire), 4096);

        let _ = std::fs::remove_file(&path);
    }
}
