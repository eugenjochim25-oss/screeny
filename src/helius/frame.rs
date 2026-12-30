// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Binary frame decoding for Helius preconfirmations and preprocessed
//! transactions, plus the wire-format classifier shared by both streams.
//!
//! # Why this is not JSON
//!
//! `preconfSubscribe` and `preprocessedSubscribe` deliver notifications as
//! **binary** WebSocket frames: a fixed routing prefix followed by the raw
//! Solana wire transaction. Parsing them through `serde_json` would mean
//! base64-decoding and re-encoding on the hot path, which is exactly the cost
//! this module exists to remove.
//!
//! # The preconf header (18 bytes)
//!
//! ```text
//! offset 0   version   u8        always 1 today; an unknown version is dropped
//! offset 1   slot      u64 LE
//! offset 9   tx_index  u64 LE
//! offset 17  status    u8        0 = failed, 1 = Helius success, 2 = BAM/unknown
//! offset 18  ..        raw Solana wire transaction (legacy, v0 or v1)
//! ```
//!
//! # The preprocessed prefix (73 bytes)
//!
//! ```text
//! offset 0   version   u8        always 1 today; an unknown version is dropped
//! offset 1   slot      u64 LE
//! offset 9   signature 64 bytes  the transaction's leading signature
//! offset 73  ..        raw Solana wire transaction (legacy, v0 or v1)
//! ```
//!
//! The prefix signature is the transaction's first signature, so a frame is
//! only accepted when the wire agrees with it. That check also keeps a bare
//! wire that happens to open with the version byte from being misread as a
//! notification.
//!
//! # Wire versions
//!
//! A legacy Solana wire transaction starts with a compact-u16 signature count,
//! followed by the signatures and then the message. When the high bit of the
//! first byte is set the transaction is versioned and the low seven bits carry
//! the version (`0` = v0, `1` = v1). v0 keeps the legacy order. v1 (SIMD-0385)
//! reverses it: the message comes first and the signatures close the wire.
//! [`crate::helius::v1`] reads that layout, because the locked `solana-sdk` 2.x
//! has no v1 model.

use std::fmt;

use crate::chains::solana::solana_sdk::transaction::VersionedTransaction;

use super::v1;

/// Length of the preconf routing header in bytes.
pub const PRECONF_HEADER_LEN: usize = 18;

/// The only preconf frame version this build understands.
pub const PRECONF_VERSION: u8 = 1;

/// Length of one ed25519 signature on the wire.
pub const SIGNATURE_LEN: usize = 64;

/// The `status` byte of a preconf frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreconfStatus {
    /// The leader's transaction failed; copying it would copy a revert.
    Failed,
    /// Helius executed it successfully.
    HeliusSuccess,
    /// A BAM preconfirmation: earlier, but not yet a confirmed leader result.
    BamPreconf,
    /// A status this build does not know; dropped unless explicitly allowed.
    Unknown(u8),
}

impl PreconfStatus {
    /// Classify the header byte.
    pub fn from_byte(byte: u8) -> Self {
        match byte {
            0 => Self::Failed,
            1 => Self::HeliusSuccess,
            2 => Self::BamPreconf,
            other => Self::Unknown(other),
        }
    }

    /// Whether a copy may be triggered from a frame with this status.
    ///
    /// A failed frame never qualifies. A BAM preconfirmation only qualifies
    /// when the operator opted into the earlier, riskier stream.
    pub fn is_copyable(self, allow_bam: bool) -> bool {
        match self {
            Self::HeliusSuccess => true,
            Self::BamPreconf => allow_bam,
            Self::Failed | Self::Unknown(_) => false,
        }
    }
}

/// The transaction version encoded in the wire prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireKind {
    /// Pre-versioned transaction.
    Legacy,
    /// Versioned transaction, version 0 (address lookup tables).
    V0,
    /// Versioned transaction, version 1 (SIMD-0385).
    V1,
}

/// A decoded preconf frame borrowing the raw wire transaction.
#[derive(Debug)]
pub struct PreconfFrame<'a> {
    /// Frame format version (1 today).
    pub version: u8,
    /// The slot the transaction was scheduled in.
    pub slot: u64,
    /// The transaction's index inside that slot.
    pub tx_index: u64,
    /// The leader status of the transaction.
    pub status: PreconfStatus,
    /// Raw wire transaction bytes, starting at the signature count.
    pub wire: &'a [u8],
}

impl<'a> PreconfFrame<'a> {
    /// Decode one binary notification sent by `preconfSubscribe`.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, FrameError> {
        if bytes.len() < PRECONF_HEADER_LEN + 1 {
            return Err(FrameError::TooShort {
                len: bytes.len(),
                needed: PRECONF_HEADER_LEN + 1,
            });
        }
        let version = bytes[0];
        if version != PRECONF_VERSION {
            return Err(FrameError::UnsupportedFrameVersion(version));
        }
        let slot = u64::from_le_bytes(
            bytes[1..9]
                .try_into()
                .map_err(|_| FrameError::Malformed("slot slice"))?,
        );
        let tx_index = u64::from_le_bytes(
            bytes[9..17]
                .try_into()
                .map_err(|_| FrameError::Malformed("tx_index slice"))?,
        );
        let status = PreconfStatus::from_byte(bytes[17]);
        let wire = &bytes[PRECONF_HEADER_LEN..];
        // Reject a header whose payload is not a transaction at all: a status
        // frame with no signature section would otherwise poison the dedupe map.
        wire_signature(wire)?;
        Ok(Self {
            version,
            slot,
            tx_index,
            status,
            wire,
        })
    }

    /// The leading signature, used as the deduplication key.
    pub fn signature(&self) -> Result<[u8; SIGNATURE_LEN], FrameError> {
        wire_signature(self.wire)
    }

    /// Decode the payload into a `VersionedTransaction` the rest of the stack
    /// understands.
    ///
    /// Legacy and v0 decode through the SDK. A v1 payload is read by
    /// [`crate::helius::v1`] and presented as a legacy message, since the
    /// locked `solana-sdk` 2.x has no v1 model.
    pub fn transaction(&self) -> Result<VersionedTransaction, FrameError> {
        decode_wire(self.wire)
    }
}

/// Length of the preprocessed notification prefix in bytes.
pub const PREPROCESSED_PREFIX_LEN: usize = 73;

/// The only preprocessed notification version this build understands.
pub const PREPROCESSED_VERSION: u8 = 1;

/// A decoded `preprocessedSubscribe` notification borrowing the raw wire
/// transaction.
///
/// Unlike a preconf frame, the preprocessed notification names the transaction
/// in its prefix: the slot it was seen in and its leading signature. The
/// signature is checked against the wire, so a bare wire that happens to open
/// with the version byte is not mistaken for a framed one.
#[derive(Debug)]
pub struct PreprocessedFrame<'a> {
    /// Frame format version (1 today).
    pub version: u8,
    /// The slot the transaction was processed in.
    pub slot: u64,
    /// The transaction's leading signature.
    pub signature: [u8; SIGNATURE_LEN],
    /// Raw wire transaction bytes, starting at the signature count or the
    /// version prefix.
    pub wire: &'a [u8],
}

impl<'a> PreprocessedFrame<'a> {
    /// Decode one binary notification sent by `preprocessedSubscribe`.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, FrameError> {
        if bytes.len() < PREPROCESSED_PREFIX_LEN + 1 {
            return Err(FrameError::TooShort {
                len: bytes.len(),
                needed: PREPROCESSED_PREFIX_LEN + 1,
            });
        }
        let version = bytes[0];
        if version != PREPROCESSED_VERSION {
            return Err(FrameError::UnsupportedFrameVersion(version));
        }
        let slot = u64::from_le_bytes(
            bytes[1..9]
                .try_into()
                .map_err(|_| FrameError::Malformed("slot slice"))?,
        );
        let mut signature = [0u8; SIGNATURE_LEN];
        signature.copy_from_slice(&bytes[9..PREPROCESSED_PREFIX_LEN]);
        let wire = &bytes[PREPROCESSED_PREFIX_LEN..];
        if wire_signature(wire)? != signature {
            return Err(FrameError::Malformed(
                "preprocessed prefix signature disagrees with the wire",
            ));
        }
        Ok(Self {
            version,
            slot,
            signature,
            wire,
        })
    }
}

/// A binary frame that may or may not carry the 18-byte preconf header.
#[derive(Debug)]
pub enum DetectedFrame<'a> {
    /// A frame from `preconfSubscribe`.
    Preconf(PreconfFrame<'a>),
    /// A bare wire transaction, as delivered by `preprocessedSubscribe` and
    /// some LaserStream notifications.
    RawWire(&'a [u8]),
}

impl<'a> DetectedFrame<'a> {
    /// The raw wire bytes either way.
    pub fn wire(&self) -> &'a [u8] {
        match self {
            Self::Preconf(frame) => frame.wire,
            Self::RawWire(wire) => wire,
        }
    }

    /// The leading signature either way.
    pub fn signature(&self) -> Result<[u8; SIGNATURE_LEN], FrameError> {
        wire_signature(self.wire())
    }
}

/// The `message_type` byte that opens a slot lifecycle notification.
pub const SLOT_STATUS_TYPE: u8 = 128;

/// Length of a slot lifecycle notification: the type byte, the slot, the step.
pub const SLOT_STATUS_LEN: usize = 10;

/// The lifecycle step a slot notification reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotStatus {
    /// The leader created the slot's bank: it is taking transactions now.
    BankCreated,
    /// The leader froze the bank: the slot is complete.
    BankFrozen,
}

/// A slot lifecycle notification sent by `preconfSubscribe` when it is asked
/// for `includeSlotStatus`.
///
/// ```text
/// offset 0   message_type  u8   always 128 (0x80)
/// offset 1   slot          u64 LE
/// offset 9   status        u8   0 = bank created, 1 = bank frozen
/// ```
///
/// The frame carries no transaction, so it is never mistaken for one: a preconf
/// frame opens with its version byte (1) and no wire transaction is ten bytes
/// long.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotFrame {
    /// The slot the event belongs to.
    pub slot: u64,
    /// Which step of the slot's life the event reports.
    pub status: SlotStatus,
}

impl SlotFrame {
    /// Decode a slot lifecycle notification.
    pub fn parse(bytes: &[u8]) -> Result<Self, FrameError> {
        if bytes.len() != SLOT_STATUS_LEN {
            return Err(FrameError::Malformed("slot status length"));
        }
        if bytes[0] != SLOT_STATUS_TYPE {
            return Err(FrameError::Malformed("not a slot status frame"));
        }
        let slot = u64::from_le_bytes(
            bytes[1..9]
                .try_into()
                .map_err(|_| FrameError::Malformed("slot slice"))?,
        );
        let status = match bytes[9] {
            0 => SlotStatus::BankCreated,
            1 => SlotStatus::BankFrozen,
            other => return Err(FrameError::UnknownSlotStatus(other)),
        };
        Ok(Self { slot, status })
    }
}

/// Whether a binary frame is a slot lifecycle notification.
pub fn is_slot_status(bytes: &[u8]) -> bool {
    bytes.len() == SLOT_STATUS_LEN && bytes[0] == SLOT_STATUS_TYPE
}

/// Classify a binary notification without knowing which stream produced it.
///
/// Ambiguity is real: a preconf header starts with `0x01`, which is also the
/// signature count of every single-signer legacy transaction. For legacy and v0
/// the discriminator is that only one of the two interpretations yields a valid
/// transaction past the offset. A v1 payload cannot be bincode-decoded at all,
/// so there the wire prefix settles it: only a v1 payload opens with `0x81`
/// right behind the header.
pub fn detect(bytes: &[u8]) -> Result<DetectedFrame<'_>, FrameError> {
    if bytes.len() > PRECONF_HEADER_LEN && bytes[0] == PRECONF_VERSION && matches!(bytes[17], 0..=2)
    {
        if let Ok(frame) = PreconfFrame::parse(bytes) {
            let wire_is_v1 = frame.wire.first() == Some(&v1::V1_PREFIX);
            if wire_is_v1 || (decode_wire(frame.wire).is_ok() && decode_wire(bytes).is_err()) {
                return Ok(DetectedFrame::Preconf(frame));
            }
        }
    }
    wire_signature(bytes)?;
    Ok(DetectedFrame::RawWire(bytes))
}

/// The version prefix of a wire transaction.
pub fn wire_kind(wire: &[u8]) -> Result<WireKind, FrameError> {
    let first = *wire
        .first()
        .ok_or(FrameError::TooShort { len: 0, needed: 1 })?;
    if first & 0x80 == 0 {
        return Ok(WireKind::Legacy);
    }
    match first & 0x7f {
        0 => Ok(WireKind::V0),
        1 => Ok(WireKind::V1),
        other => Err(FrameError::UnsupportedTransactionVersion(other)),
    }
}

/// The leading signature of a wire transaction.
///
/// Legacy and v0 keep the signature section in front of the message, so the
/// signature can be read without decoding. v1 closes the wire with its
/// signatures, so the message is walked first.
pub fn wire_signature(wire: &[u8]) -> Result<[u8; SIGNATURE_LEN], FrameError> {
    let first = *wire
        .first()
        .ok_or(FrameError::TooShort { len: 0, needed: 1 })?;
    if first & 0x80 != 0 && first & 0x7f == 1 {
        // v1 puts the message before the signatures.
        return v1::parse(wire)?
            .signature()
            .ok_or(FrameError::NoSignatures);
    }
    let mut pos = 0usize;
    if first & 0x80 != 0 {
        // Versioned: the version byte precedes the signature count.
        pos = 1;
    }
    let (count, payload_start) = compact_u16(wire, pos)?;
    if count == 0 {
        return Err(FrameError::NoSignatures);
    }
    let end = payload_start
        .checked_add(SIGNATURE_LEN)
        .ok_or(FrameError::Malformed("signature offset overflows"))?;
    if wire.len() < end {
        return Err(FrameError::TruncatedSignatures {
            needed: end,
            len: wire.len(),
        });
    }
    let mut signature = [0u8; SIGNATURE_LEN];
    signature.copy_from_slice(&wire[payload_start..end]);
    Ok(signature)
}

/// Decode a wire transaction, whichever version it carries.
pub fn decode_wire(wire: &[u8]) -> Result<VersionedTransaction, FrameError> {
    match wire_kind(wire)? {
        WireKind::Legacy | WireKind::V0 => {
            bincode::deserialize(wire).map_err(|e| FrameError::MalformedWire(e.to_string()))
        }
        WireKind::V1 => Ok(v1::parse(wire)?.to_versioned_transaction()),
    }
}

/// Read a compact-u16 (the Solana length prefix) at `pos`.
fn compact_u16(bytes: &[u8], pos: usize) -> Result<(usize, usize), FrameError> {
    let mut value = 0usize;
    let mut shift = 0u32;
    let mut cursor = pos;
    for _ in 0..3 {
        let byte = *bytes.get(cursor).ok_or(FrameError::TooShort {
            len: bytes.len(),
            needed: cursor + 1,
        })?;
        value |= usize::from(byte & 0x7f) << shift;
        cursor += 1;
        if byte & 0x80 == 0 {
            return Ok((value, cursor));
        }
        shift += 7;
    }
    Err(FrameError::Malformed(
        "signature count is not a compact-u16",
    ))
}

/// Everything that can be wrong with a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameError {
    /// The buffer is shorter than the header or the signature section.
    TooShort {
        /// Actual length.
        len: usize,
        /// Required length.
        needed: usize,
    },
    /// A preconf frame version this build does not know.
    UnsupportedFrameVersion(u8),
    /// A transaction version this build cannot model.
    UnsupportedTransactionVersion(u8),
    /// A transaction v1 whose message or signature block does not decode.
    V1(v1::V1Error),
    /// The signature section is empty.
    NoSignatures,
    /// The buffer ends inside the signature section.
    TruncatedSignatures {
        /// Bytes needed for the first signature.
        needed: usize,
        /// Bytes available.
        len: usize,
    },
    /// The wire payload does not decode.
    MalformedWire(String),
    /// A fixed-width slice did not line up.
    Malformed(&'static str),
    /// A slot lifecycle frame carries a step this build does not know.
    UnknownSlotStatus(u8),
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooShort { len, needed } => {
                write!(f, "frame too short: {len} bytes, need {needed}")
            }
            Self::UnsupportedFrameVersion(version) => {
                write!(f, "unsupported preconf frame version {version}")
            }
            Self::UnsupportedTransactionVersion(version) => {
                write!(f, "unsupported transaction version {version}")
            }
            Self::V1(error) => write!(f, "v1 transaction does not decode: {error}"),
            Self::NoSignatures => write!(f, "transaction carries no signatures"),
            Self::TruncatedSignatures { needed, len } => {
                write!(f, "signature section truncated: {len} bytes, need {needed}")
            }
            Self::MalformedWire(detail) => write!(f, "wire transaction does not decode: {detail}"),
            Self::Malformed(detail) => write!(f, "malformed frame: {detail}"),
            Self::UnknownSlotStatus(status) => {
                write!(f, "unknown slot status {status}")
            }
        }
    }
}

impl std::error::Error for FrameError {}

impl From<v1::V1Error> for FrameError {
    fn from(error: v1::V1Error) -> Self {
        Self::V1(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chains::solana::solana_sdk::{
        hash::Hash,
        message::VersionedMessage,
        pubkey::Pubkey,
        signature::{Keypair, Signature, Signer},
        transaction::Transaction,
    };
    use std::str::FromStr;

    /// The raw wire of the real `palletswastaken` buy at 13:46:09 UTC on
    /// 2026-12-06: a 944-byte Solana transaction v1 (SIMD-0385). The target
    /// signs v1, so this fixture is the contract the frame layer has to meet.
    const V1_BUY: &[u8] = include_bytes!("../../tests/fixtures/helius/palletswastaken-v1-buy.bin");

    const V1_BUY_SIGNATURE: &str =
        "26Z2HJ5bsxBpkBJ6Hce2r93J8Euzq1JWfG2C9dhhbgdh7FXmwPhKHmpq4FjBMtdVtbQngiRYdL3zJbiYk8yH9NCM";

    const V1_BUY_WALLET: &str = "6AhH7XGofKCU3NGrYNGA8DFmFdw7CtY34CzfTs3u99sm";
    const V1_BUY_AXIOM_ROUTER: &str = "FLASHX8DrLbgeR8FcfNV1F5krxYcYMUdBkrP1EPBtxB9";

    fn v1_buy_signature() -> [u8; SIGNATURE_LEN] {
        *Signature::from_str(V1_BUY_SIGNATURE)
            .expect("the on-chain signature is base58")
            .as_array()
    }

    fn signed_legacy_wire() -> Vec<u8> {
        let payer = Keypair::new();
        let recipient = Keypair::new().pubkey();
        let instruction = crate::chains::solana::solana_system_interface::instruction::transfer(
            &payer.pubkey(),
            &recipient,
            1_000,
        );
        let transaction = Transaction::new_signed_with_payer(
            &[instruction],
            Some(&payer.pubkey()),
            &[&payer],
            Hash::new_unique(),
        );
        bincode::serialize(&VersionedTransaction::from(transaction)).expect("wire bytes")
    }

    fn wrap_preconf(wire: &[u8], slot: u64, tx_index: u64, status: u8) -> Vec<u8> {
        let mut frame = Vec::with_capacity(PRECONF_HEADER_LEN + wire.len());
        frame.push(PRECONF_VERSION);
        frame.extend_from_slice(&slot.to_le_bytes());
        frame.extend_from_slice(&tx_index.to_le_bytes());
        frame.push(status);
        frame.extend_from_slice(wire);
        frame
    }

    #[test]
    fn a_preconf_frame_exposes_its_header_and_wire_payload() {
        let wire = signed_legacy_wire();
        let bytes = wrap_preconf(&wire, 301_234_567, 42, 1);
        let frame = PreconfFrame::parse(&bytes).expect("valid frame");
        assert_eq!(frame.version, PRECONF_VERSION);
        assert_eq!(frame.slot, 301_234_567);
        assert_eq!(frame.tx_index, 42);
        assert_eq!(frame.status, PreconfStatus::HeliusSuccess);
        assert_eq!(frame.wire, wire.as_slice());
        assert_eq!(frame.signature().unwrap(), wire_signature(&wire).unwrap());
        assert!(frame.transaction().is_ok());
    }

    #[test]
    fn a_short_or_unknown_version_frame_is_rejected() {
        assert!(matches!(
            PreconfFrame::parse(&[PRECONF_VERSION; 10]),
            Err(FrameError::TooShort { .. })
        ));

        let wire = signed_legacy_wire();
        let mut bytes = wrap_preconf(&wire, 1, 0, 1);
        bytes[0] = 9;
        assert!(matches!(
            PreconfFrame::parse(&bytes),
            Err(FrameError::UnsupportedFrameVersion(9))
        ));
    }

    fn wrap_preprocessed(wire: &[u8], slot: u64, signature: &[u8; SIGNATURE_LEN]) -> Vec<u8> {
        let mut frame = Vec::with_capacity(PREPROCESSED_PREFIX_LEN + wire.len());
        frame.push(PREPROCESSED_VERSION);
        frame.extend_from_slice(&slot.to_le_bytes());
        frame.extend_from_slice(signature);
        frame.extend_from_slice(wire);
        frame
    }

    #[test]
    fn a_preprocessed_frame_exposes_its_prefix_and_wire_payload() {
        let signature = v1_buy_signature();
        let bytes = wrap_preprocessed(V1_BUY, 478_186_701, &signature);
        let frame = PreprocessedFrame::parse(&bytes).expect("valid frame");
        assert_eq!(frame.version, PREPROCESSED_VERSION);
        assert_eq!(frame.slot, 478_186_701);
        assert_eq!(frame.signature, signature);
        assert_eq!(frame.wire, V1_BUY);
    }

    #[test]
    fn a_short_or_unknown_preprocessed_frame_is_rejected() {
        assert!(matches!(
            PreprocessedFrame::parse(&[PREPROCESSED_VERSION; 10]),
            Err(FrameError::TooShort { .. })
        ));

        let signature = v1_buy_signature();
        let mut bytes = wrap_preprocessed(V1_BUY, 1, &signature);
        bytes[0] = 9;
        assert!(matches!(
            PreprocessedFrame::parse(&bytes),
            Err(FrameError::UnsupportedFrameVersion(9))
        ));
    }

    #[test]
    fn a_bare_wire_is_not_mistaken_for_a_preprocessed_frame() {
        // A one-signature legacy wire opens with 0x01, the frame version. The
        // prefix signature it would imply is not the wire's own signature, so
        // the frame parser has to refuse it.
        let wire = signed_legacy_wire();
        assert!(PreprocessedFrame::parse(&wire).is_err());
    }

    #[test]
    fn a_frame_without_a_signature_section_is_rejected() {
        let mut bytes = vec![PRECONF_VERSION; PRECONF_HEADER_LEN];
        bytes.extend_from_slice(&[0u8; 8]);
        assert!(PreconfFrame::parse(&bytes).is_err());
    }

    #[test]
    fn status_bytes_map_to_copyability() {
        assert_eq!(PreconfStatus::from_byte(0), PreconfStatus::Failed);
        assert_eq!(PreconfStatus::from_byte(1), PreconfStatus::HeliusSuccess);
        assert_eq!(PreconfStatus::from_byte(2), PreconfStatus::BamPreconf);
        assert_eq!(PreconfStatus::from_byte(7), PreconfStatus::Unknown(7));

        assert!(!PreconfStatus::Failed.is_copyable(true));
        assert!(PreconfStatus::HeliusSuccess.is_copyable(false));
        assert!(!PreconfStatus::BamPreconf.is_copyable(false));
        assert!(PreconfStatus::BamPreconf.is_copyable(true));
        assert!(!PreconfStatus::Unknown(9).is_copyable(true));
    }

    #[test]
    fn legacy_and_v0_wire_prefixes_are_classified() {
        let legacy = signed_legacy_wire();
        assert_eq!(wire_kind(&legacy).unwrap(), WireKind::Legacy);

        // A v0 transaction is a legacy body behind the 0x80 version prefix.
        let mut v0 = Vec::with_capacity(legacy.len() + 1);
        v0.push(0x80);
        v0.extend_from_slice(&legacy);
        assert_eq!(wire_kind(&v0).unwrap(), WireKind::V0);

        // A v1 prefix is classified by the prefix alone, but its layout is
        // reversed (message first, signatures last), so a legacy body behind
        // 0x81 is not a v1 transaction. The real v1 fixture tests below cover
        // the actual layout.
        let mut v1 = vec![0x81u8];
        v1.extend_from_slice(&[0x00; 96]);
        assert_eq!(wire_kind(&v1).unwrap(), WireKind::V1);
        assert!(matches!(decode_wire(&v1), Err(FrameError::V1(_))));
    }

    #[test]
    fn a_real_v1_transaction_reads_its_signature_from_behind_the_message() {
        assert_eq!(wire_kind(V1_BUY).unwrap(), WireKind::V1);
        assert_eq!(wire_signature(V1_BUY).unwrap(), v1_buy_signature());
    }

    #[test]
    fn a_preconf_header_over_a_real_v1_payload_is_stripped_by_the_header_alone() {
        // The preprocessed stream wraps the wire in the 18-byte header. Both
        // the header and a single-signature legacy wire open with 0x01, and a
        // v1 payload cannot be told apart from a header by trying to decode
        // it, so the strip has to work from the frame header itself.
        let frame = wrap_preconf(V1_BUY, 478_186_701, 4, 1);
        match detect(&frame).expect("detected") {
            DetectedFrame::Preconf(parsed) => {
                assert_eq!(parsed.slot, 478_186_701);
                assert_eq!(parsed.tx_index, 4);
                assert_eq!(parsed.wire, V1_BUY);
                assert_eq!(parsed.signature().unwrap(), v1_buy_signature());
            }
            DetectedFrame::RawWire(_) => panic!("a v1 preconf frame was misread as a raw wire"),
        }

        match detect(V1_BUY).expect("detected") {
            DetectedFrame::RawWire(bytes) => assert_eq!(bytes, V1_BUY),
            DetectedFrame::Preconf(_) => panic!("a bare v1 wire was misread as a frame"),
        }
    }

    #[test]
    fn a_real_v1_wire_decodes_into_the_message_shape_the_decoder_reads() {
        let transaction = decode_wire(V1_BUY).expect("the v1 wire decodes");
        let VersionedMessage::Legacy(message) = &transaction.message else {
            panic!("a v1 message has to be presented in the legacy message shape");
        };
        assert_eq!(message.header.num_required_signatures, 1);
        assert_eq!(message.account_keys.len(), 23);
        assert_eq!(message.instructions.len(), 3);
        assert_eq!(
            message.account_keys[0],
            Pubkey::from_str(V1_BUY_WALLET).unwrap()
        );
        assert_eq!(
            message.account_keys[17],
            Pubkey::from_str(V1_BUY_AXIOM_ROUTER).unwrap()
        );
        assert_eq!(transaction.signatures.len(), 1);
        assert_eq!(*transaction.signatures[0].as_array(), v1_buy_signature());
    }

    #[test]
    fn a_truncated_signature_section_is_reported_not_read_past_the_end() {
        let mut wire = signed_legacy_wire();
        wire.truncate(10);
        assert!(matches!(
            wire_signature(&wire),
            Err(FrameError::TruncatedSignatures { .. })
        ));
    }

    #[test]
    fn an_empty_signature_count_is_reported() {
        assert_eq!(wire_signature(&[0u8, 0, 0]), Err(FrameError::NoSignatures));
    }

    #[test]
    fn detection_prefers_the_preconf_reading_only_when_the_payload_is_a_transaction() {
        let wire = signed_legacy_wire();
        let frame = wrap_preconf(&wire, 77, 3, 2);
        match detect(&frame).expect("detected") {
            DetectedFrame::Preconf(parsed) => {
                assert_eq!(parsed.slot, 77);
                assert_eq!(parsed.status, PreconfStatus::BamPreconf);
            }
            DetectedFrame::RawWire(_) => panic!("preconf frame misread as a raw transaction"),
        }

        // A bare wire transaction (the preprocessed stream) stays raw even though
        // its first byte is also 0x01.
        match detect(&wire).expect("detected") {
            DetectedFrame::RawWire(bytes) => assert_eq!(bytes, wire.as_slice()),
            DetectedFrame::Preconf(_) => panic!("raw transaction misread as a preconf frame"),
        }
    }

    #[test]
    fn garbage_is_rejected_rather_than_treated_as_a_signal() {
        assert!(detect(&[0xff; 5]).is_err());
        assert!(detect(&[]).is_err());
    }

    fn slot_status(slot: u64, status: u8) -> Vec<u8> {
        let mut bytes = vec![SLOT_STATUS_TYPE];
        bytes.extend_from_slice(&slot.to_le_bytes());
        bytes.push(status);
        bytes
    }

    #[test]
    fn a_slot_status_frame_reads_its_slot_and_its_lifecycle_step() {
        let created = SlotFrame::parse(&slot_status(301_234_567, 0)).expect("bank created");
        assert_eq!(
            created,
            SlotFrame {
                slot: 301_234_567,
                status: SlotStatus::BankCreated
            }
        );
        let frozen = SlotFrame::parse(&slot_status(301_234_567, 1)).expect("bank frozen");
        assert_eq!(frozen.slot, 301_234_567);
        assert_eq!(frozen.status, SlotStatus::BankFrozen);
    }

    #[test]
    fn only_a_ten_byte_frame_with_the_slot_status_type_is_one() {
        assert!(is_slot_status(&slot_status(5, 1)));

        // A transaction never has this shape: a preconf frame opens with its
        // version byte and a raw v0 transaction is far longer than ten bytes.
        assert!(!is_slot_status(&[SLOT_STATUS_TYPE; 11]));
        assert!(!is_slot_status(&slot_status(5, 1)[..9]));
        assert!(!is_slot_status(&wrap_preconf(
            &signed_legacy_wire(),
            5,
            0,
            1
        )));
        assert_eq!(
            SlotFrame::parse(&[0x01; SLOT_STATUS_LEN]),
            Err(FrameError::Malformed("not a slot status frame"))
        );
        assert_eq!(
            SlotFrame::parse(&[SLOT_STATUS_TYPE; 4]),
            Err(FrameError::Malformed("slot status length"))
        );
        assert_eq!(
            SlotFrame::parse(&slot_status(5, 7)),
            Err(FrameError::UnknownSlotStatus(7))
        );
    }
}
