//! A fast deterministic hasher for the pillar's in-process lookup tables.
//!
//! Every qALC hash table is lookup-only: ids, column merges, interned
//! carriers, and key sets either never iterate or reduce their iteration to
//! an order-free count, exact sum, or sorted output. The std `RandomState`
//! therefore buys nothing here but SipHash's per-write cost, which
//! dominated the carrier walk. This hasher is a word-at-a-time
//! multiply-rotate accumulator (the FxHash recurrence) closed by a
//! SplitMix64 finalizer so that low and high bits are both usable as
//! bucket indices. It is not DoS-resistant and does not need to be: the
//! keys are machine states, not attacker input.
//!
//! Hash values are process-internal. Nothing derived from them is written
//! to a report, checkpoint, fixture, or commitment; those use the typed
//! wire encoding and SHA-256 (`crate::hash`).

use std::hash::{BuildHasherDefault, Hash, Hasher};

const MULTIPLIER: u64 = 0xf135_7aea_2e62_a9c5;

/// Word-at-a-time deterministic hasher (see the module documentation).
#[derive(Clone, Copy, Debug, Default)]
pub struct FastHasher {
    hash: u64,
}

impl FastHasher {
    #[inline]
    fn add(&mut self, word: u64) {
        self.hash = (self.hash.rotate_left(26) ^ word).wrapping_mul(MULTIPLIER);
    }
}

impl Hasher for FastHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (words, rest) = bytes.as_chunks::<8>();
        for word in words {
            self.add(u64::from_le_bytes(*word));
        }
        if !rest.is_empty() {
            let mut word = [0u8; 8];
            word[..rest.len()].copy_from_slice(rest);
            // The tail length rides in the top byte, which a short tail
            // never fills, so tails of different lengths stay distinct.
            self.add(u64::from_le_bytes(word) ^ ((rest.len() as u64) << 56));
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add(u64::from(i));
    }

    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.add(u64::from(i));
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add(u64::from(i));
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add(i);
    }

    #[inline]
    fn write_u128(&mut self, i: u128) {
        self.add(i as u64);
        self.add((i >> 64) as u64);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add(i as u64);
    }

    #[inline]
    fn finish(&self) -> u64 {
        // SplitMix64 finalizer.
        let mut z = self.hash;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

/// `BuildHasher` for [`FastHasher`].
pub type FastBuild = BuildHasherDefault<FastHasher>;

/// A lookup-only hash map under [`FastHasher`].
pub type HashMap<K, V> = std::collections::HashMap<K, V, FastBuild>;

/// A lookup-only hash set under [`FastHasher`].
pub type HashSet<T> = std::collections::HashSet<T, FastBuild>;

/// The [`FastHasher`] content hash of one value.
#[inline]
pub fn hash_one<T: Hash + ?Sized>(value: &T) -> u64 {
    let mut hasher = FastHasher::default();
    value.hash(&mut hasher);
    hasher.finish()
}

/// A first-touch interning index over a caller-owned `Vec`: ids in
/// insertion order, each key's hash computed once by the caller and stored
/// beside its id, and open addressing over ids keyed by that stored hash.
/// Growth re-buckets the stored hashes and never re-hashes a key; a probe
/// asks the caller for full equality only on a stored-hash hit, so a
/// duplicate costs one hash and no allocation.
///
/// A table splits into a compact 1-byte control tag array (`ctrl: Vec<u8>`,
/// 512 KiB at 524k slots — fits in L3/SLC across all workers!) and a parallel
/// `ids: Vec<u32>` array touched only on the ~1/255 tag matches.
#[derive(Debug)]
pub struct HashIndex {
    hashes: Vec<u64>,
    /// `0` is empty; `1..=255` is the nonzero top-byte tag of `hash`.
    ctrl: Vec<u8>,
    /// Interned id at each occupied slot (valid iff `ctrl[slot] != 0`).
    ids: Vec<u32>,
}

impl Default for HashIndex {
    fn default() -> Self {
        Self::new()
    }
}

impl HashIndex {
    pub fn new() -> Self {
        Self {
            hashes: Vec::new(),
            ctrl: vec![0; 8],
            ids: vec![0; 8],
        }
    }

    #[inline(always)]
    fn tag(hash: u64) -> u8 {
        let t = (hash >> 56) as u8;
        if t == 0 {
            1
        } else {
            t
        }
    }

    /// Cap retained capacity after an oversized carrier (e.g. a 300k retry)
    /// while preserving reusable pages up to `max_entries`. Note that a
    /// 300k-state carrier grows `hashes` via doubling to 524,288, so callers
    /// expecting 300k reuse pass `max_entries >= 524_288`.
    pub fn reset_capped(&mut self, max_entries: usize) {
        self.hashes.clear();
        if self.hashes.capacity() > max_entries {
            self.hashes = Vec::new();
            self.ctrl = vec![0; 8];
            self.ids = vec![0; 8];
        } else {
            self.ctrl.fill(0);
        }
    }

    /// The number of interned ids.
    pub fn len(&self) -> usize {
        self.hashes.len()
    }

    /// `Ok(id)` of the interned key with this `hash` for which `is_match`
    /// holds, or `Err(id)` after recording `hash` as the next id — the
    /// caller then appends the key at that id.
    #[inline]
    pub fn find_or_insert(
        &mut self,
        hash: u64,
        mut is_match: impl FnMut(usize) -> bool,
    ) -> Result<usize, usize> {
        let tag = Self::tag(hash);
        let mask = self.ctrl.len() - 1;
        let mut slot = hash as usize & mask;
        loop {
            let c = self.ctrl[slot];
            if c == 0 {
                break;
            }
            if c == tag {
                let id = self.ids[slot] as usize;
                if self.hashes[id] == hash && is_match(id) {
                    return Ok(id);
                }
            }
            slot = (slot + 1) & mask;
        }
        let id = self.hashes.len();
        let id32 = u32::try_from(id).expect("HashIndex ids fit in 32 bits");
        self.ctrl[slot] = tag;
        self.ids[slot] = id32;
        self.hashes.push(hash);
        // 2/3 load factor keeps 524,288 slots valid up to 349,525 entries,
        // avoiding a 524k -> 1M rehash right before CANONICAL_STATE_CAP = 300k.
        if self.hashes.len() * 3 > self.ctrl.len() * 2 {
            self.grow();
        }
        Err(id)
    }

    fn grow(&mut self) {
        let new_len = self.ctrl.len() * 2;
        let mut ctrl = vec![0u8; new_len];
        let mut ids = vec![0u32; new_len];
        let mask = new_len - 1;
        for (id, &hash) in self.hashes.iter().enumerate() {
            let mut slot = hash as usize & mask;
            while ctrl[slot] != 0 {
                slot = (slot + 1) & mask;
            }
            ctrl[slot] = Self::tag(hash);
            ids[slot] = id as u32;
        }
        self.ctrl = ctrl;
        self.ids = ids;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_and_length_sensitive() {
        assert_eq!(hash_one(&[1u8, 2, 3][..]), hash_one(&[1u8, 2, 3][..]));
        assert_ne!(hash_one(&[0u8][..]), hash_one(&[0u8, 0][..]));
        assert_ne!(hash_one("ab"), hash_one("ba"));
        let mut a = FastHasher::default();
        a.write(&[0; 3]);
        let mut b = FastHasher::default();
        b.write(&[0; 4]);
        assert_ne!(a.finish(), b.finish());
    }

    #[test]
    fn hash_index_is_first_touch_and_collision_safe() {
        // Every key shares one hash, so ids rest on the equality callback
        // alone, across several growths.
        let mut keys: Vec<u32> = Vec::new();
        let mut index = HashIndex::new();
        for round in 0..2 {
            for key in 0..100u32 {
                match index.find_or_insert(7, |id| keys[id] == key) {
                    Ok(id) => assert!(round == 1 && id == key as usize),
                    Err(id) => {
                        assert!(round == 0 && id == keys.len());
                        keys.push(key);
                    }
                }
            }
        }
        assert_eq!(index.len(), 100);
    }
}
