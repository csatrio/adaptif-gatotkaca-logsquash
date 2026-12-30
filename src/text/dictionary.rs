//! The word hash and the assumed cost of a word in the dictionary limit (DESIGN.md 5.2). The dictionary itself, the
//! map from a word to its ordinal, is part of [`crate::words::Words`].

/// Assumed memory cost of one word of the store, in bytes: `StoreOptions::dictionary_bytes / ENTRY_COST_BYTES` words
/// fit before [`crate::Error::DictionaryFull`].
pub const ENTRY_COST_BYTES: usize = 32;

/// xxh3-64 with the salt as the seed: the hash of words, of block checksums and of string equality keys.
pub fn xxh3(bytes: &[u8], salt: u64) -> u64 {
    crate::helpers::xxhash::xxh3::xxh3_64_with_seed(bytes, salt)
}
