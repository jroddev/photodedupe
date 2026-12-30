//! Exact Multi-Index Hashing over 64-bit pHashes.
//!
//! The 64-bit hash is split into 8 x 8-bit bands stored in hash maps. For a query hash we
//! probe, in each band, the exact byte value and all 8 one-bit variants. Any pair with
//! Hamming distance <= 10 must agree in some band with at most 1 differing bit (otherwise each
//! of the 8 bands would hold at least 2 differing bits, i.e. >= 16 differing bits), so this
//! lookup is exact for the gate threshold while staying far below O(n^2).

use std::collections::HashMap;

pub const MIH_BANDS: usize = 8;
pub const MIH_BAND_BITS: u32 = 8;

pub struct MihIndex {
    bands: Vec<HashMap<u8, Vec<usize>>>,
    len: usize,
}

fn band_byte(hash: u64, band: usize) -> u8 {
    ((hash >> (MIH_BAND_BITS * band as u32)) & 0xff) as u8
}

impl MihIndex {
    pub fn build(hashes: &[u64]) -> Self {
        let mut bands: Vec<HashMap<u8, Vec<usize>>> = vec![HashMap::new(); MIH_BANDS];
        for (idx, &h) in hashes.iter().enumerate() {
            for (b, map) in bands.iter_mut().enumerate() {
                map.entry(band_byte(h, b)).or_default().push(idx);
            }
        }
        Self {
            bands,
            len: hashes.len(),
        }
    }

    /// All indices whose band contrasts may be within Hamming <= 10 of `hash`. Deduplicated
    /// and returned in ascending index order for deterministic downstream processing.
    pub fn candidates(&self, hash: u64) -> Vec<usize> {
        let mut seen = vec![false; self.len];
        let mut out = Vec::new();
        for (b, map) in self.bands.iter().enumerate() {
            let base = band_byte(hash, b);
            // variant 0 = exact, variants 1..=8 = one flipped bit
            for variant in 0..=8u8 {
                let key = if variant == 0 {
                    base
                } else {
                    base ^ (1u8 << (variant - 1))
                };
                if let Some(indices) = map.get(&key) {
                    for &i in indices {
                        if !seen[i] {
                            seen[i] = true;
                            out.push(i);
                        }
                    }
                }
            }
        }
        out.sort_unstable();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::hamming;

    #[test]
    fn finds_every_pair_within_threshold() {
        // deterministic pseudo-random hashes plus engineered pairs differing in all 8 bands
        // with 1 bit each (hamming 8) and with 2 bits in 5 bands (hamming 10).
        let mut hashes: Vec<u64> = Vec::new();
        let mut state = 0x1234_5678_9abc_def0u64;
        for _ in 0..400 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            hashes.push(state);
        }
        let base = hashes[0];
        // hamming 8: one flipped bit in each band -> shares no exact band byte, probes catch it
        let mut all_bands_flipped = base;
        for b in 0..8 {
            all_bands_flipped ^= 1u64 << (8 * b + 3);
        }
        hashes.push(all_bands_flipped);
        assert_eq!(hamming(base, all_bands_flipped), 8);

        // hamming 10 spread across bands
        let mut spread = base;
        let flips = [(0, 1), (1, 2), (2, 5), (3, 2), (4, 6), (5, 3), (6, 7), (7, 4)];
        // 1+1+1+1+1+1+1+1 = 8, add two more bits in band 0 and 4 -> band0 has 3 bits (<=1? no)
        // instead: band0: 2 bits, band1: 2 bits, bands 2..7: 1 bit each = 2+2+6 = 10
        for (b, bit) in flips {
            spread ^= 1u64 << (8 * b + bit);
        }
        spread ^= 1u64 | (1u64 << 8);
        assert_eq!(hamming(base, spread), 10);
        hashes.push(spread);

        let index = MihIndex::build(&hashes);
        let cands = index.candidates(base);
        for (j, &h) in hashes.iter().enumerate() {
            if hamming(base, h) <= 10 {
                assert!(
                    cands.contains(&j),
                    "missing candidate {j} with hamming {}",
                    hamming(base, h)
                );
            }
        }
        // and a hash at hamming 11 may or may not be candidate, but verification filters it
    }
}
