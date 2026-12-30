// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! EVM primitives for code that must not name the vendor.
//!
//! Keccak-256, hexadecimal text and a local secp256k1 key, handed out as bytes and
//! text: a caller outside `src/chains/evm` passes a hash and gets a signature back
//! without an alloy type crossing the boundary.

use alloy::primitives::{hex, B256};
use alloy::signers::local::PrivateKeySigner;
use alloy::signers::SignerSync;

/// The size of a secp256k1 private key.
const KEY_LEN: usize = 32;

/// Keccak-256 of `bytes`.
pub fn keccak256(bytes: &[u8]) -> [u8; 32] {
    alloy::primitives::keccak256(bytes).into()
}

/// `bytes` as lower-case hexadecimal, without a `0x` prefix.
pub fn hex_encode(bytes: &[u8]) -> String {
    hex::encode(bytes)
}

/// The bytes `text` stands for, with or without a `0x` prefix; `None` when `text` is
/// not hexadecimal or has an odd number of digits.
pub fn hex_decode(text: &str) -> Option<Vec<u8>> {
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    hex::decode(digits).ok()
}

/// A secp256k1 private key held in memory.
///
/// The key never prints: the type has no `Debug` and no accessor for the key.
pub struct LocalKey {
    signer: PrivateKeySigner,
}

impl LocalKey {
    /// The key behind `bytes`; `None` unless they are exactly 32 bytes and a valid
    /// secp256k1 key.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != KEY_LEN {
            return None;
        }
        PrivateKeySigner::from_slice(bytes)
            .ok()
            .map(|signer| LocalKey { signer })
    }

    /// The address of the key: lower-case hexadecimal with a `0x` prefix.
    pub fn address_hex(&self) -> String {
        format!("{:#x}", self.signer.address())
    }

    /// The signature of the 32-byte `hash`: `r` and `s` as 32 bytes each, then `v`,
    /// which is 27 or 28. `None` when the key cannot sign.
    pub fn sign_hash(&self, hash: &[u8; 32]) -> Option<[u8; 65]> {
        let signature = self.signer.sign_hash_sync(&B256::from(*hash)).ok()?;
        Some(signature.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{Signature, B256};

    /// The key of the integer one, whose address is the best-known test address.
    const KEY_ONE: [u8; 32] = {
        let mut bytes = [0u8; 32];
        bytes[31] = 1;
        bytes
    };

    #[test]
    fn keccak256_matches_the_known_answers() {
        assert_eq!(
            hex_encode(&keccak256(b"")),
            "c5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470"
        );
        assert_eq!(
            hex_encode(&keccak256(b"abc")),
            "4e03657aea45a94fc7d47ba826c8d667c0d1e6e33a64a036ec44f58fa12d6c45"
        );
    }

    #[test]
    fn hex_encode_writes_lower_case_digits_without_a_prefix() {
        assert_eq!(hex_encode(&[0x00, 0x0f, 0xff]), "000fff");
        assert_eq!(hex_encode(&[]), "");
    }

    #[test]
    fn hex_decode_reads_digits_with_and_without_a_prefix() {
        let expected = Some(vec![0x00, 0x0f, 0xff]);
        assert_eq!(hex_decode("000fff"), expected);
        assert_eq!(hex_decode("0x000fff"), expected);
        assert_eq!(hex_decode("0X000FFF"), expected);
        assert_eq!(hex_decode(""), Some(Vec::new()));
    }

    #[test]
    fn hex_decode_refuses_anything_that_is_not_whole_bytes() {
        assert_eq!(hex_decode("abc"), None);
        assert_eq!(hex_decode("zz"), None);
        assert_eq!(hex_decode("0x0g"), None);
    }

    #[test]
    fn a_key_yields_its_address() {
        let key = LocalKey::from_bytes(&KEY_ONE).expect("the key of one is valid");
        assert_eq!(
            key.address_hex(),
            "0x7e5f4552091a69125d5dfcb7b8c2659029395bdf"
        );
    }

    #[test]
    fn a_key_that_is_not_a_secp256k1_key_is_refused() {
        assert!(LocalKey::from_bytes(&[0u8; 32]).is_none());
        assert!(LocalKey::from_bytes(&[1u8; 31]).is_none());
        assert!(LocalKey::from_bytes(&[1u8; 33]).is_none());
    }

    #[test]
    fn a_signature_belongs_to_the_key_that_signed() {
        let key = LocalKey::from_bytes(&KEY_ONE).expect("the key of one is valid");
        let hash = keccak256(b"abc");
        let bytes = key.sign_hash(&hash).expect("the hash signs");
        assert!(bytes[64] == 27 || bytes[64] == 28, "v is {}", bytes[64]);

        let signature = Signature::from_raw_array(&bytes).expect("65 bytes are a signature");
        let recovered = signature
            .recover_address_from_prehash(&B256::from(hash))
            .expect("the signature recovers");
        assert_eq!(format!("{recovered:#x}"), key.address_hex());
    }

    #[test]
    fn signing_the_same_hash_twice_gives_the_same_signature() {
        let key = LocalKey::from_bytes(&KEY_ONE).expect("the key of one is valid");
        let first = key.sign_hash(&keccak256(b"abc")).expect("the hash signs");
        let second = key.sign_hash(&keccak256(b"abc")).expect("the hash signs");
        assert_eq!(first, second);
        assert_ne!(
            key.sign_hash(&keccak256(b"abd")).expect("the hash signs"),
            first
        );
    }

    #[test]
    fn a_key_can_move_between_threads() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<LocalKey>();
    }
}
