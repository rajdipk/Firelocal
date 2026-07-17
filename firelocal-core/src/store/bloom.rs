//! A small, dependency-free bloom filter used to skip SST files that
//! definitely do not contain a key.

use std::hash::{Hash, Hasher};

const BITS_PER_KEY: usize = 10;
const NUM_HASHES: u32 = 7;
const MIN_BITS: usize = 64;

#[derive(Debug, Clone)]
pub struct BloomFilter {
    bits: Vec<u8>,
    k: u32,
}

impl BloomFilter {
    /// Create a filter sized for roughly `n` keys (~10 bits/key, ~1% FPR).
    pub fn with_capacity(n: usize) -> Self {
        let m = (n * BITS_PER_KEY).max(MIN_BITS);
        Self {
            bits: vec![0u8; m.div_ceil(8)],
            k: NUM_HASHES,
        }
    }

    fn bit_positions(&self, key: &[u8]) -> impl Iterator<Item = usize> + '_ {
        // Double hashing: position_i = h1 + i * h2 (mod m)
        let m = self.bits.len() * 8;
        let h1 = seeded_hash(key, 0x51_7c_c1_b7);
        let h2 = seeded_hash(key, 0x27_22_0a_95) | 1; // odd stride
        (0..self.k as u64).map(move |i| (h1.wrapping_add(i.wrapping_mul(h2)) % m as u64) as usize)
    }

    pub fn insert(&mut self, key: &[u8]) {
        let positions: Vec<usize> = self.bit_positions(key).collect();
        for pos in positions {
            self.bits[pos / 8] |= 1 << (pos % 8);
        }
    }

    /// False means the key is definitely absent; true means it may exist.
    pub fn contains(&self, key: &[u8]) -> bool {
        self.bit_positions(key)
            .all(|pos| self.bits[pos / 8] & (1 << (pos % 8)) != 0)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + self.bits.len());
        out.extend_from_slice(&self.k.to_le_bytes());
        out.extend_from_slice(&(self.bits.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.bits);
        out
    }

    pub fn from_bytes(data: &[u8]) -> Option<Self> {
        if data.len() < 8 {
            return None;
        }
        let k = u32::from_le_bytes(data[0..4].try_into().ok()?);
        let len = u32::from_le_bytes(data[4..8].try_into().ok()?) as usize;
        if k == 0 || k > 64 || data.len() < 8 + len {
            return None;
        }
        Some(Self {
            bits: data[8..8 + len].to_vec(),
            k,
        })
    }

    pub fn serialized_len(&self) -> usize {
        8 + self.bits.len()
    }
}

fn seeded_hash(key: &[u8], seed: u64) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    seed.hash(&mut hasher);
    key.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_false_negatives() {
        let mut bloom = BloomFilter::with_capacity(1000);
        for i in 0..1000 {
            bloom.insert(format!("users/{i}").as_bytes());
        }
        for i in 0..1000 {
            assert!(bloom.contains(format!("users/{i}").as_bytes()));
        }
    }

    #[test]
    fn mostly_rejects_absent_keys() {
        let mut bloom = BloomFilter::with_capacity(1000);
        for i in 0..1000 {
            bloom.insert(format!("users/{i}").as_bytes());
        }
        let false_positives = (0..1000)
            .filter(|i| bloom.contains(format!("absent/{i}").as_bytes()))
            .count();
        assert!(
            false_positives < 50,
            "false positive rate too high: {false_positives}/1000"
        );
    }

    #[test]
    fn roundtrips_through_bytes() {
        let mut bloom = BloomFilter::with_capacity(10);
        bloom.insert(b"users/alice");
        let restored = BloomFilter::from_bytes(&bloom.to_bytes()).unwrap();
        assert!(restored.contains(b"users/alice"));
        assert!(!restored.contains(b"users/nope"));
    }
}
