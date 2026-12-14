//! Fast non-cryptographic hasher (`FastHash` / `FastMap` / `FastSet`) for
//! in-memory pointer, handle, and integer tables. Never used for persisted
//! shader caches or cryptographic contexts.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

#[derive(Default)]
pub struct FastHasher(u64);

impl Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            self.write_u64(u64::from_le_bytes(chunk.try_into().unwrap()));
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            let mut tail = 0u64;
            for (i, &b) in rem.iter().enumerate() {
                tail |= u64::from(b) << (i * 8);
            }
            self.write_u64(tail ^ ((rem.len() as u64) << 56));
        }
    }

    #[inline]
    fn write_u64(&mut self, x: u64) {
        let h = (self.0 ^ x ^ (x >> 32)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.0 = h ^ (h >> 29);
    }

    #[inline]
    fn write_usize(&mut self, x: usize) {
        self.write_u64(x as u64);
    }

    #[inline]
    fn write_u32(&mut self, x: u32) {
        self.write_u64(u64::from(x));
    }

    #[inline]
    fn write_i32(&mut self, x: i32) {
        self.write_u64(u64::from(x as u32));
    }

    #[inline]
    fn write_u16(&mut self, x: u16) {
        self.write_u64(u64::from(x));
    }

    #[inline]
    fn write_u8(&mut self, x: u8) {
        self.write_u64(u64::from(x));
    }
}

pub type FastHash = BuildHasherDefault<FastHasher>;
pub type FastMap<K, V> = HashMap<K, V, FastHash>;
pub type FastSet<K> = HashSet<K, FastHash>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_map_handles_integer_and_string_keys() {
        let mut map: FastMap<usize, u32> = FastMap::default();
        for i in 0..128usize {
            map.insert(i * 16, i as u32);
        }
        assert_eq!(map.get(&(17 * 16)), Some(&17));
        let mut smap: FastMap<&str, u32> = FastMap::default();
        smap.insert("alpha", 1);
        smap.insert("alpha_beta", 2);
        assert_eq!(smap.get("alpha"), Some(&1));
        assert_eq!(smap.get("alpha_beta"), Some(&2));
    }
}
