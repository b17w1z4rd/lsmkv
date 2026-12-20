//! Bloom filter using Kirsch–Mitzenmacher double hashing over two 64-bit
//! FNV-1a variants, sized for a target false-positive rate.

use crate::codec::{get_u32, get_u64, put_u32, put_u64};

#[derive(Debug, Clone)]
pub struct Bloom {
    bits: Vec<u64>,
    nbits: u64,
    k: u32,
}

fn fnv1a(data: &[u8], seed: u64) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64 ^ seed;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    // final avalanche (splitmix64) so nearby keys spread across the bitmap
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

impl Bloom {
    /// Creates a filter for `n` items at false-positive probability `fp`.
    pub fn new(n: usize, fp: f64) -> Self {
        let n = n.max(1) as f64;
        let ln2 = std::f64::consts::LN_2;
        let m = (-(n * fp.ln()) / (ln2 * ln2)).ceil().max(64.0) as u64;
        let k = ((m as f64 / n) * ln2).round().clamp(1.0, 30.0) as u32;
        let words = m.div_ceil(64) as usize;
        Bloom {
            bits: vec![0; words],
            nbits: words as u64 * 64,
            k,
        }
    }

    fn positions(&self, key: &[u8]) -> impl Iterator<Item = u64> + '_ {
        let h1 = fnv1a(key, 0);
        let h2 = fnv1a(key, 0x9e37_79b9_7f4a_7c15) | 1;
        (0..self.k as u64).map(move |i| h1.wrapping_add(i.wrapping_mul(h2)) % self.nbits)
    }

    pub fn insert(&mut self, key: &[u8]) {
        let pos: Vec<u64> = self.positions(key).collect();
        for p in pos {
            self.bits[(p / 64) as usize] |= 1 << (p % 64);
        }
    }

    pub fn may_contain(&self, key: &[u8]) -> bool {
        self.positions(key)
            .all(|p| self.bits[(p / 64) as usize] & (1 << (p % 64)) != 0)
    }

    pub fn encode(&self, buf: &mut Vec<u8>) {
        put_u64(buf, self.nbits);
        put_u32(buf, self.k);
        for w in &self.bits {
            put_u64(buf, *w);
        }
    }

    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < 12 {
            return None;
        }
        let nbits = get_u64(buf, 0);
        let k = get_u32(buf, 8);
        let words = (nbits / 64) as usize;
        if nbits == 0 || buf.len() < 12 + words * 8 {
            return None;
        }
        let bits = (0..words).map(|i| get_u64(buf, 12 + i * 8)).collect();
        Some(Bloom { bits, nbits, k })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_false_negatives_and_low_fp() {
        let mut b = Bloom::new(10_000, 0.01);
        for i in 0..10_000u32 {
            b.insert(format!("key-{i}").as_bytes());
        }
        for i in 0..10_000u32 {
            assert!(b.may_contain(format!("key-{i}").as_bytes()));
        }
        let fp = (0..10_000u32)
            .filter(|i| b.may_contain(format!("other-{i}").as_bytes()))
            .count();
        assert!(fp < 250, "false positive rate too high: {fp}/10000");
    }

    #[test]
    fn roundtrip() {
        let mut b = Bloom::new(100, 0.01);
        b.insert(b"x");
        let mut buf = Vec::new();
        b.encode(&mut buf);
        let d = Bloom::decode(&buf).unwrap();
        assert!(d.may_contain(b"x"));
    }
}
