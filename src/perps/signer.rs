// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Signing of exchange actions with the API wallet's key.
//!
//! L1 actions are signed the way the exchange's own Python client signs them: the
//! action is packed as MessagePack and hashed together with the nonce, the vault flag
//! and the expiry; the hash becomes the `connectionId` of a phantom agent, and that
//! agent is signed as EIP-712 typed data. The tests compare every step against vectors
//! produced by that client.

use serde::{Deserialize, Serialize};

use super::actions::Action;
use super::error::SignerError;
use crate::chains::evm::primitives::{hex_decode, hex_encode, keccak256, LocalKey};

/// The EIP-712 type of the domain the exchange uses for L1 actions.
const DOMAIN_TYPE: &str =
    "EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)";

/// The EIP-712 type of the phantom agent.
const AGENT_TYPE: &str = "Agent(string source,bytes32 connectionId)";

/// A signature as the exchange expects it: `r` and `s` as 32-byte hex, `v` as 27 or 28.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signature {
    pub r: String,
    pub s: String,
    pub v: u8,
}

/// The API wallet's key, used only to sign exchange actions.
pub struct AgentSigner {
    key: LocalKey,
}

impl AgentSigner {
    /// Read a key written as `0x` followed by 64 hexadecimal digits.
    pub fn from_hex(secret: &str) -> Result<Self, SignerError> {
        let trimmed = secret.trim();
        let body = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
            .ok_or(SignerError::Format)?;
        let bytes = hex_decode(body)
            .filter(|bytes| bytes.len() == 32)
            .ok_or(SignerError::Format)?;
        let key = LocalKey::from_bytes(&bytes).ok_or(SignerError::Key)?;
        Ok(AgentSigner { key })
    }

    /// The address of the API wallet, lower-cased.
    pub fn address_hex(&self) -> String {
        self.key.address_hex()
    }

    /// Sign an L1 action. `vault` is the sub-account the action is for, if any.
    pub fn sign_l1(
        &self,
        action: &Action,
        nonce: u64,
        vault: Option<[u8; 20]>,
        expires_after: Option<u64>,
        is_mainnet: bool,
    ) -> Result<Signature, SignerError> {
        let connection_id = action.action_hash(nonce, vault, expires_after);
        let source = if is_mainnet { "a" } else { "b" };
        let digest = agent_digest(source, connection_id);
        let bytes = self.key.sign_hash(&digest).ok_or(SignerError::Sign)?;
        Ok(Signature {
            r: format!("0x{}", hex_encode(&bytes[..32])),
            s: format!("0x{}", hex_encode(&bytes[32..64])),
            v: bytes[64],
        })
    }
}

/// The EIP-712 digest of the phantom agent for a connection id.
fn agent_digest(source: &str, connection_id: [u8; 32]) -> [u8; 32] {
    let domain_type_hash = keccak256(DOMAIN_TYPE.as_bytes());
    let mut domain = Vec::with_capacity(160);
    domain.extend_from_slice(domain_type_hash.as_slice());
    domain.extend_from_slice(keccak256(b"Exchange").as_slice());
    domain.extend_from_slice(keccak256(b"1").as_slice());
    // chainId 1337 as a 32-byte word.
    let mut chain_id = [0u8; 32];
    chain_id[24..].copy_from_slice(&1337u64.to_be_bytes());
    domain.extend_from_slice(&chain_id);
    // verifyingContract: the zero address.
    domain.extend_from_slice(&[0u8; 32]);
    let domain_separator = keccak256(&domain);

    let mut agent = Vec::with_capacity(96);
    agent.extend_from_slice(keccak256(AGENT_TYPE.as_bytes()).as_slice());
    agent.extend_from_slice(keccak256(source.as_bytes()).as_slice());
    agent.extend_from_slice(&connection_id);
    let agent_hash = keccak256(&agent);

    let mut digest = [0u8; 66];
    digest[0] = 0x19;
    digest[1] = 0x01;
    digest[2..34].copy_from_slice(domain_separator.as_slice());
    digest[34..].copy_from_slice(agent_hash.as_slice());
    keccak256(&digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::perps::actions::ExchangeRequest;
    use serde_json::json;

    /// Vectors produced by the exchange's own Python client with a throwaway key.
    const VECTORS: &str = include_str!("../../tests/fixtures/perps/hl_signing_vectors.json");

    #[derive(Deserialize)]
    struct VectorFile {
        signer: String,
        domain_type_hash: String,
        agent_type_hash: String,
        private_key: String,
        vectors: Vec<Vector>,
    }

    #[derive(Deserialize)]
    struct Vector {
        name: String,
        action: Action,
        vault_address: Option<String>,
        nonce: u64,
        expires_after: Option<u64>,
        is_mainnet: bool,
        msgpack_hex: String,
        action_hash: String,
        signature: Signature,
    }

    fn vectors() -> VectorFile {
        serde_json::from_str(VECTORS).expect("the recorded vectors parse")
    }

    /// A hex number as 32 bytes, so that a leading zero does not matter.
    fn word(text: &str) -> [u8; 32] {
        let body = text.trim_start_matches("0x");
        let padded = format!("{body:0>64}");
        let bytes = hex_decode(&padded).expect("a 32-byte hex number");
        bytes.try_into().expect("exactly 32 bytes")
    }

    fn vault_bytes(vector: &Vector) -> Option<[u8; 20]> {
        vector.vault_address.as_ref().map(|address| {
            let bytes = hex_decode(address.trim_start_matches("0x")).expect("a 20-byte address");
            bytes.try_into().expect("exactly 20 bytes")
        })
    }

    #[test]
    fn the_typed_data_type_strings_are_the_ones_the_exchange_uses() {
        let file = vectors();
        assert_eq!(
            format!("0x{}", hex_encode(&keccak256(DOMAIN_TYPE.as_bytes()))),
            file.domain_type_hash
        );
        assert_eq!(
            format!("0x{}", hex_encode(&keccak256(AGENT_TYPE.as_bytes()))),
            file.agent_type_hash
        );
    }

    #[test]
    fn every_vector_reproduces_the_message_pack_bytes() {
        for vector in vectors().vectors {
            let packed = hex_encode(&vector.action.msgpack());
            assert_eq!(packed, vector.msgpack_hex, "vector {}", vector.name);
        }
    }

    #[test]
    fn every_vector_reproduces_the_action_hash() {
        for vector in vectors().vectors {
            let hash = vector.action.action_hash(
                vector.nonce,
                vault_bytes(&vector),
                vector.expires_after,
            );
            assert_eq!(
                hash,
                word(&vector.action_hash),
                "vector {}",
                vector.name
            );
        }
    }

    #[test]
    fn every_vector_reproduces_the_signature() {
        let file = vectors();
        let signer = AgentSigner::from_hex(&file.private_key).expect("the recorded key parses");
        for vector in &file.vectors {
            let signature = signer
                .sign_l1(
                    &vector.action,
                    vector.nonce,
                    vault_bytes(vector),
                    vector.expires_after,
                    vector.is_mainnet,
                )
                .expect("the action signs");
            assert_eq!(
                word(&signature.r),
                word(&vector.signature.r),
                "r of vector {}",
                vector.name
            );
            assert_eq!(
                word(&signature.s),
                word(&vector.signature.s),
                "s of vector {}",
                vector.name
            );
            assert_eq!(signature.v, vector.signature.v, "v of vector {}", vector.name);
        }
    }

    #[test]
    fn the_signer_address_is_derived_from_the_key() {
        let file = vectors();
        let signer = AgentSigner::from_hex(&file.private_key).expect("the recorded key parses");
        assert_eq!(signer.address_hex(), file.signer.to_lowercase());
    }

    #[test]
    fn a_key_that_is_not_32_hexadecimal_digits_is_refused() {
        let refused = |secret: &str| AgentSigner::from_hex(secret).err();
        assert_eq!(refused(""), Some(SignerError::Format));
        assert_eq!(
            refused("6f142508b4eea641e33cb2a0161221105086a84584c74245ca463a49effea30b"),
            Some(SignerError::Format)
        );
        assert_eq!(
            refused("0x6f142508b4eea641e33cb2a0161221105086a84584c74245ca463a49effea30"),
            Some(SignerError::Format)
        );
        assert_eq!(
            refused("0xzz142508b4eea641e33cb2a0161221105086a84584c74245ca463a49effea30b"),
            Some(SignerError::Format)
        );
        assert_eq!(refused(&format!("0x{}", "00".repeat(32))), Some(SignerError::Key));
    }

    #[test]
    fn the_request_carries_the_action_the_nonce_and_the_signature() {
        let file = vectors();
        let signer = AgentSigner::from_hex(&file.private_key).expect("the recorded key parses");
        let vector = &file.vectors[0];
        let signature = signer
            .sign_l1(&vector.action, vector.nonce, None, None, vector.is_mainnet)
            .expect("the action signs");
        let request = ExchangeRequest {
            action: &vector.action,
            nonce: vector.nonce,
            signature: signature.clone(),
            vault_address: None,
            expires_after: None,
        };
        let value = serde_json::to_value(&request).unwrap();
        assert_eq!(
            value,
            json!({
                "action": {"type":"order","orders":[{"a":0,"b":true,"p":"47000","s":"0.001",
                    "r":false,"t":{"limit":{"tif":"Ioc"}}}],"grouping":"na"},
                "nonce": 1794355200000u64,
                "signature": {"r": signature.r, "s": signature.s, "v": signature.v},
                "vaultAddress": null,
                "expiresAfter": null
            })
        );
    }
}
