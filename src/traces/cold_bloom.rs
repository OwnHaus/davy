//! The bloom filter of a cold span block's trace ids: [`BITS_PER_ID`] bits
//! for each distinct id and [`HASHES`] hashes, so about 0.05% of the
//! blocks a trace is not in let a lookup through ("Cold span files" in
//! `docs/design.md`).
//!
//! The bits are a whole number of 64-bit words, little endian, and bit
//! `b` is bit `b % 64` of word `b / 64`. The `i`th hash of an id is
//! `h1 + i * h2` modulo the bits, with `h1` and `h2` mixed from its two
//! halves by [`mix`]. Trace ids are mostly random, but some carry a time
//! in their first bytes, so both halves are mixed. The hashes are part of
//! the format: a change needs a new version.

/// Bits for each distinct trace id of a block.
pub(crate) const BITS_PER_ID: usize = 16;
/// Hashes per trace id.
pub(crate) const HASHES: u64 = 11;
/// The smallest bloom: one word.
pub(crate) const MIN_BYTES: usize = 8;

/// The bloom of `ids`, which may repeat.
pub(crate) fn build(ids: &mut Vec<[u8; 16]>) -> Vec<u8> {
    ids.sort_unstable();
    ids.dedup();
    let words = (ids.len() * BITS_PER_ID).div_ceil(64).max(1);
    let mut bits = vec![0u64; words];
    let m = 64 * words as u64;
    for id in ids.iter() {
        for b in positions(id, m) {
            bits[usize::try_from(b / 64).unwrap_or(0)] |= 1 << (b % 64);
        }
    }
    bits.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// Whether the bloom `bloom` may hold `id`: false only when it does not.
pub(crate) fn may_hold(bloom: &[u8], id: &[u8; 16]) -> bool {
    let m = 8 * bloom.len() as u64;
    if m == 0 {
        return false;
    }
    positions(id, m).all(|b| {
        let byte = bloom[usize::try_from(b / 8).unwrap_or(0)];
        byte & 1 << (b % 8) != 0
    })
}

/// Whether a bloom of `len` bytes may be that of a block of `rows` rows:
/// whole words, and no more than the rows' ids could need.
pub(crate) fn sane_len(len: usize, rows: u32) -> bool {
    let most = (rows as usize * BITS_PER_ID).div_ceil(64).max(1) * 8;
    len >= MIN_BYTES && len.is_multiple_of(8) && len <= most
}

/// The bits `id` sets in a bloom of `m` bits. A word's bit `b % 64` is
/// the byte `b / 8`'s bit `b % 8`, as the words are little endian.
fn positions(id: &[u8; 16], m: u64) -> impl Iterator<Item = u64> {
    let (low, high) = id.split_at(8);
    let low = u64::from_le_bytes(low.try_into().unwrap_or_default());
    let high = u64::from_le_bytes(high.try_into().unwrap_or_default());
    let h1 = mix(low ^ mix(high));
    let h2 = mix(high.wrapping_add(0x9e37_79b9_7f4a_7c15) ^ low.rotate_left(32)) | 1;
    (0..HASHES).map(move |i| h1.wrapping_add(i.wrapping_mul(h2)) % m)
}

/// The finalizer of SplitMix64: every bit of `z` moves every bit out.
fn mix(mut z: u64) -> u64 {
    z = (z ^ z >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ z >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ z >> 31
}

#[cfg(test)]
#[path = "cold_bloom_tests.rs"]
mod tests;
