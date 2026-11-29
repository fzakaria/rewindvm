//! Randomness from the kernel on every draw. A branch of an exploration
//! reseeds the guest kernel's generator, so a draw after the branch differs
//! from the same draw in its parent; a generator seeded once at start-up,
//! before the warm root, would make every branch draw the same.

use std::fs::File;
use std::io::Read;
use std::time::Duration;

pub struct Rng(File);

impl Rng {
    pub fn open() -> Rng {
        Rng(File::open("/dev/urandom").expect("open /dev/urandom"))
    }

    pub fn u64(&mut self) -> u64 {
        let mut b = [0u8; 8];
        self.0.read_exact(&mut b).expect("read /dev/urandom");
        u64::from_le_bytes(b)
    }

    /// Uniform in `lo..hi`.
    pub fn below(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.u64() % (hi - lo)
    }

    /// Uniform in `lo..hi` milliseconds.
    pub fn ms(&mut self, lo: u64, hi: u64) -> Duration {
        Duration::from_micros(self.below(lo * 1000, hi * 1000))
    }
}
