//! Internal FNV-based hash used for query fingerprints and in-process lookup.

use core::hash::Hasher;

pub(crate) struct FnvHasher(u64);

impl FnvHasher {
    const PRIME: u64 = 0x100000001b3;

    pub(crate) fn new() -> Self {
        Self(0xcbf29ce484222325)
    }
}

// All inlined, so that a loop over many ids keeps the state in a register. Each step waits for the
// one before, which takes several times as long through memory.
impl Hasher for FnvHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline(always)]
    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= *byte as u64;
            self.0 = self.0.wrapping_mul(Self::PRIME);
        }
    }

    #[inline(always)]
    fn write_u32(&mut self, i: u32) {
        #[cfg(target_endian = "little")]
        if i <= u16::MAX.into() {
            // Small world tokens hash as [lo, hi, 0, 0]. After mixing hi,
            // both zero bytes only multiply the state by the FNV prime.
            let first = (self.0 ^ u64::from(i as u8)).wrapping_mul(Self::PRIME);
            self.0 = (first ^ u64::from(i >> 8)).wrapping_mul(Self::PRIME.wrapping_pow(3));
            return;
        }
        self.write(&i.to_ne_bytes());
    }

    #[inline(always)]
    fn write_u64(&mut self, i: u64) {
        self.0 ^= i;
        self.0 = self.0.wrapping_mul(Self::PRIME);
    }

    #[inline(always)]
    fn write_usize(&mut self, i: usize) {
        self.write_u64(i as u64);
    }
}
