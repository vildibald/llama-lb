//! Client API keys.

use std::fmt::Write;

use rand::{RngExt, distr::Alphanumeric};
use sha2::{Digest, Sha256};

const PREFIX: &str = "llb_";
/// 43 base62 characters carry 256 bits.
const RANDOM_CHARS: usize = 43;
/// How much of a key is stored for display.
const DISPLAY_CHARS: usize = 8;

pub fn generate() -> String {
    let random = rand::rng()
        .sample_iter(Alphanumeric)
        .take(RANDOM_CHARS)
        .map(char::from);
    PREFIX.chars().chain(random).collect()
}

/// Lowercase hex SHA-256. A key is random and long, so a slow, salted hash would add nothing.
pub fn hash(key: &str) -> String {
    Sha256::digest(key.as_bytes())
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

pub fn display_prefix(key: &str) -> String {
    key.chars().take(DISPLAY_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_different_keys_of_the_documented_form() {
        let key = generate();
        assert_eq!(key.len(), 47);
        let random = key.strip_prefix("llb_").unwrap();
        assert!(random.bytes().all(|b| b.is_ascii_alphanumeric()));
        assert_ne!(key, generate());
        assert_eq!(display_prefix(&key), key[..8]);
    }

    #[test]
    fn hashes_to_hex() {
        assert_eq!(
            hash("test"),
            "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
        );
    }
}
