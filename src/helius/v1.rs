// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! A minimal reader for Solana transaction v1 (SIMD-0385).
//!
//! The locked `solana-sdk` 2.3.1 has no v1 message model: it recognises the
//! `0x81` wire prefix and refuses to decode past it. Targets that sign v1 would
//! therefore never reach the fast path, even though the bytes carry everything
//! the decoder needs.
//!
//! This module reads those bytes directly and presents the message in the
//! legacy shape the rest of the copy stack already understands. It is
//! zero-copy: keys, instruction payloads and signatures borrow from the input.
//!
//! # Layout
//!
//! Unlike legacy and v0, a v1 transaction puts the **message before the
//! signatures**:
//!
//! ```text
//! 0x81                    version prefix
//! MessageHeader           3 bytes (required signers, readonly signed, readonly unsigned)
//! TransactionConfigMask   u32 LE
//! lifetime                32-byte blockhash
//! num_instructions        u8 (max 64)
//! num_addresses           u8 (max 64)
//! addresses               32 bytes each (static keys, no lookup tables)
//! config values           present in mask order, each value 8 or 4 bytes
//! instruction headers     4 bytes each (program_id_index, num_accounts, data_len u16 LE)
//! instruction payloads    accounts then data, in header order
//! signatures              num_required_signatures x 64 bytes
//! ```
//!
//! Verified byte-for-byte against the real 944-byte `palletswastaken` buy in
//! `tests/fixtures/helius/palletswastaken-v1-buy.bin`: the header is followed
//! by mask `0x0f` (16 config bytes), 23 addresses from offset 42, three
//! instruction headers at offset 794, the message ends at 880 and one 64-byte
//! signature closes the wire at 944.

use std::fmt;

use crate::chains::solana::solana_sdk::{
    hash::Hash,
    instruction::CompiledInstruction,
    message::{Message, MessageHeader, VersionedMessage},
    pubkey::Pubkey,
    signature::Signature,
    transaction::VersionedTransaction,
};

/// The wire prefix of a transaction v1: high bit set, version 1 in the low bits.
pub const V1_PREFIX: u8 = 0x81;

/// The largest transaction this reader accepts (Solana's packet limit).
pub const MAX_TRANSACTION_SIZE: usize = 4096;

/// The v1 limit on static addresses.
pub const MAX_ADDRESSES: usize = 64;

/// The v1 limit on top-level instructions.
pub const MAX_INSTRUCTIONS: usize = 64;

/// The v1 limit on required signatures.
pub const MAX_SIGNATURES: usize = 12;

/// Length of one address key on the wire.
pub const ADDRESS_SIZE: usize = 32;

/// Length of one ed25519 signature on the wire.
pub const SIGNATURE_SIZE: usize = 64;

/// `MessageHeader` (3) + config mask (4) + lifetime (32) + two counters (1 + 1).
pub const FIXED_HEADER_SIZE: usize = 41;

/// Both bits of the priority-fee pair: present together or not at all.
const PRIORITY_FEE: u32 = 0b11;
/// Compute-unit limit present.
const COMPUTE_UNIT_LIMIT: u32 = 0b100;
/// Loaded-accounts data size present.
const LOADED_ACCOUNTS_DATA_SIZE: u32 = 0b1000;
/// Heap size present.
const HEAP_SIZE: u32 = 0b10000;
/// Every mask bit this reader knows; anything else is a layout it cannot walk.
const KNOWN_BITS: u32 = 0b11111;

/// One top-level instruction, borrowing its accounts and data from the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireInstruction<'a> {
    /// Index of the program key in [`V1Message::addresses`].
    pub program_id_index: u8,
    /// Account indices, one byte each.
    pub accounts: &'a [u8],
    /// Instruction data.
    pub data: &'a [u8],
}

/// A v1 message decoded in place from the wire bytes.
#[derive(Debug)]
pub struct V1Message<'a> {
    header: MessageHeader,
    lifetime: [u8; 32],
    addresses: Vec<&'a [u8; ADDRESS_SIZE]>,
    instructions: Vec<WireInstruction<'a>>,
    signatures: Vec<&'a [u8; SIGNATURE_SIZE]>,
}

impl<'a> V1Message<'a> {
    /// The message header, in the legacy meaning of its three counters.
    pub fn header(&self) -> MessageHeader {
        self.header
    }

    /// The static keys the message indexes into.
    pub fn addresses(&self) -> &[&'a [u8; ADDRESS_SIZE]] {
        &self.addresses
    }

    /// The top-level instructions, in wire order.
    pub fn instructions(&self) -> &[WireInstruction<'a>] {
        &self.instructions
    }

    /// Every signature, in signer order.
    pub fn signatures(&self) -> &[&'a [u8; SIGNATURE_SIZE]] {
        &self.signatures
    }

    /// The first signature: the transaction id and the dedupe key.
    ///
    /// A parsed message always has at least one signature; the `Option` keeps
    /// the accessor honest for callers that only hold the type.
    pub fn signature(&self) -> Option<[u8; SIGNATURE_SIZE]> {
        self.signatures.first().map(|signature| **signature)
    }

    /// Present the message in the shape the rest of the stack consumes.
    ///
    /// The decoder and both copy builders read a legacy message; a v1 message
    /// carries the same three counters, the same static keys and the same
    /// compiled instructions, so the legacy wrapper is a faithful view rather
    /// than a guess. Address lookup tables do not exist in v1.
    pub fn to_versioned_transaction(&self) -> VersionedTransaction {
        let account_keys = self
            .addresses
            .iter()
            .map(|address| Pubkey::new_from_array(**address))
            .collect();
        let instructions = self
            .instructions
            .iter()
            .map(|instruction| CompiledInstruction {
                program_id_index: instruction.program_id_index,
                accounts: instruction.accounts.to_vec(),
                data: instruction.data.to_vec(),
            })
            .collect();
        let signatures = self
            .signatures
            .iter()
            .map(|signature| Signature::from(**signature))
            .collect();
        VersionedTransaction {
            signatures,
            message: VersionedMessage::Legacy(Message {
                header: self.header,
                account_keys,
                recent_blockhash: Hash::new_from_array(self.lifetime),
                instructions,
            }),
        }
    }
}

/// Parse a transaction v1 from its raw wire bytes.
///
/// Every read is bounds-checked and every index the message declares is
/// validated, so malformed input returns an error instead of panicking.
pub fn parse(wire: &[u8]) -> Result<V1Message<'_>, V1Error> {
    if wire.len() > MAX_TRANSACTION_SIZE {
        return Err(V1Error::TooLarge(wire.len()));
    }
    let mut reader = Reader::new(wire);
    let prefix = reader.byte()?;
    if prefix != V1_PREFIX {
        return Err(V1Error::NotV1(prefix));
    }

    let header = MessageHeader {
        num_required_signatures: reader.byte()?,
        num_readonly_signed_accounts: reader.byte()?,
        num_readonly_unsigned_accounts: reader.byte()?,
    };
    let config_mask = reader.u32()?;
    let lifetime = *reader.array::<32>()?;
    let num_instructions = reader.byte()?;
    let num_addresses = reader.byte()?;

    if header.num_required_signatures == 0 {
        return Err(V1Error::ZeroSignatures);
    }
    if usize::from(header.num_required_signatures) > MAX_SIGNATURES {
        return Err(V1Error::TooManySignatures(header.num_required_signatures));
    }
    if header.num_readonly_signed_accounts >= header.num_required_signatures {
        return Err(V1Error::ReadonlySignedNotBelowSigners {
            readonly: header.num_readonly_signed_accounts,
            signers: header.num_required_signatures,
        });
    }
    if usize::from(num_instructions) > MAX_INSTRUCTIONS {
        return Err(V1Error::TooManyInstructions(num_instructions));
    }
    if usize::from(num_addresses) > MAX_ADDRESSES {
        return Err(V1Error::TooManyAddresses(num_addresses));
    }
    let required_addresses = u16::from(header.num_required_signatures)
        + u16::from(header.num_readonly_unsigned_accounts);
    if u16::from(num_addresses) < required_addresses {
        return Err(V1Error::NotEnoughAddresses {
            addresses: num_addresses,
            needed: required_addresses,
        });
    }

    let mut addresses = Vec::with_capacity(usize::from(num_addresses));
    for _ in 0..num_addresses {
        addresses.push(reader.array::<ADDRESS_SIZE>()?);
    }
    for (index, address) in addresses.iter().enumerate() {
        if addresses[..index].contains(address) {
            return Err(V1Error::DuplicateAddress(index));
        }
    }

    reader.skip(config_size(config_mask)?)?;

    let mut headers = Vec::with_capacity(usize::from(num_instructions));
    for _ in 0..num_instructions {
        headers.push(WireInstructionHeader {
            program_id_index: reader.byte()?,
            num_accounts: reader.byte()?,
            data_len: reader.u16()?,
        });
    }

    let mut instructions = Vec::with_capacity(headers.len());
    for (index, header) in headers.iter().enumerate() {
        if header.program_id_index == 0
            || usize::from(header.program_id_index) >= addresses.len()
        {
            return Err(V1Error::ProgramIndexOutOfRange {
                instruction: index,
                index: header.program_id_index,
                addresses: addresses.len(),
            });
        }
        let accounts = reader.slice(usize::from(header.num_accounts))?;
        for account in accounts {
            if usize::from(*account) >= addresses.len() {
                return Err(V1Error::AccountIndexOutOfRange {
                    instruction: index,
                    index: *account,
                    addresses: addresses.len(),
                });
            }
        }
        let data = reader.slice(usize::from(header.data_len))?;
        instructions.push(WireInstruction {
            program_id_index: header.program_id_index,
            accounts,
            data,
        });
    }

    let mut signatures = Vec::with_capacity(usize::from(header.num_required_signatures));
    for _ in 0..header.num_required_signatures {
        signatures.push(reader.array::<SIGNATURE_SIZE>()?);
    }
    if reader.remaining() != 0 {
        return Err(V1Error::TrailingBytes {
            expected: reader.pos,
            len: wire.len(),
        });
    }

    Ok(V1Message {
        header,
        lifetime,
        addresses,
        instructions,
        signatures,
    })
}

/// The per-instruction header that precedes every instruction payload.
struct WireInstructionHeader {
    program_id_index: u8,
    num_accounts: u8,
    data_len: u16,
}

/// Bytes the config values take for a mask, in wire order.
fn config_size(mask: u32) -> Result<usize, V1Error> {
    if mask & !KNOWN_BITS != 0 {
        return Err(V1Error::UnknownConfigBits(mask));
    }
    if mask & PRIORITY_FEE != 0 && mask & PRIORITY_FEE != PRIORITY_FEE {
        return Err(V1Error::PartialPriorityFee(mask));
    }
    let mut size = 0;
    if mask & PRIORITY_FEE == PRIORITY_FEE {
        size += 8;
    }
    if mask & COMPUTE_UNIT_LIMIT != 0 {
        size += 4;
    }
    if mask & LOADED_ACCOUNTS_DATA_SIZE != 0 {
        size += 4;
    }
    if mask & HEAP_SIZE != 0 {
        size += 4;
    }
    Ok(size)
}

/// A bounds-checked cursor over the wire bytes.
struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len() - self.pos
    }

    fn byte(&mut self) -> Result<u8, V1Error> {
        let byte = *self.bytes.get(self.pos).ok_or(V1Error::TooShort {
            needed: self.pos + 1,
            len: self.bytes.len(),
        })?;
        self.pos += 1;
        Ok(byte)
    }

    fn array<const N: usize>(&mut self) -> Result<&'a [u8; N], V1Error> {
        let rest = self.bytes.get(self.pos..).ok_or(V1Error::TooShort {
            needed: self.pos,
            len: self.bytes.len(),
        })?;
        let chunk = rest.first_chunk::<N>().ok_or(V1Error::TooShort {
            needed: self.pos + N,
            len: self.bytes.len(),
        })?;
        self.pos += N;
        Ok(chunk)
    }

    fn u16(&mut self) -> Result<u16, V1Error> {
        Ok(u16::from_le_bytes(*self.array::<2>()?))
    }

    fn u32(&mut self) -> Result<u32, V1Error> {
        Ok(u32::from_le_bytes(*self.array::<4>()?))
    }

    fn slice(&mut self, len: usize) -> Result<&'a [u8], V1Error> {
        let end = self.pos.checked_add(len).ok_or(V1Error::TooShort {
            needed: usize::MAX,
            len: self.bytes.len(),
        })?;
        let slice = self.bytes.get(self.pos..end).ok_or(V1Error::TooShort {
            needed: end,
            len: self.bytes.len(),
        })?;
        self.pos = end;
        Ok(slice)
    }

    fn skip(&mut self, len: usize) -> Result<(), V1Error> {
        self.slice(len).map(|_| ())
    }
}

/// Everything that can be wrong with a transaction v1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum V1Error {
    /// The wire does not open with the v1 prefix.
    NotV1(u8),
    /// The wire ends inside a field the header announced.
    TooShort {
        /// Bytes needed.
        needed: usize,
        /// Bytes available.
        len: usize,
    },
    /// The wire exceeds the packet limit.
    TooLarge(usize),
    /// The config mask names bits this reader cannot walk.
    UnknownConfigBits(u32),
    /// Exactly one of the two priority-fee bits is set.
    PartialPriorityFee(u32),
    /// A v1 message requires at least one signer.
    ZeroSignatures,
    /// More required signatures than v1 allows.
    TooManySignatures(u8),
    /// More instructions than v1 allows.
    TooManyInstructions(u8),
    /// More addresses than v1 allows.
    TooManyAddresses(u8),
    /// Every message needs one writable signer to pay.
    ReadonlySignedNotBelowSigners {
        /// Readonly signers the header declares.
        readonly: u8,
        /// Required signers the header declares.
        signers: u8,
    },
    /// Fewer addresses than the signers and readonly unsigned accounts need.
    NotEnoughAddresses {
        /// Addresses the message declares.
        addresses: u8,
        /// Addresses its header requires.
        needed: u16,
    },
    /// An address repeats; the runtime forbids it.
    DuplicateAddress(usize),
    /// An instruction's program index is zero or outside the address list.
    ProgramIndexOutOfRange {
        /// Instruction position.
        instruction: usize,
        /// Index the instruction declares.
        index: u8,
        /// Addresses available.
        addresses: usize,
    },
    /// An instruction account index is outside the address list.
    AccountIndexOutOfRange {
        /// Instruction position.
        instruction: usize,
        /// Index the instruction declares.
        index: u8,
        /// Addresses available.
        addresses: usize,
    },
    /// Bytes remain after the signature block.
    TrailingBytes {
        /// Length the message and signatures account for.
        expected: usize,
        /// Actual wire length.
        len: usize,
    },
}

impl fmt::Display for V1Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotV1(prefix) => {
                write!(f, "wire prefix {prefix:#04x} is not transaction v1")
            }
            Self::TooShort { needed, len } => {
                write!(f, "truncated v1 transaction: {len} bytes, need {needed}")
            }
            Self::TooLarge(len) => {
                write!(f, "v1 transaction is {len} bytes, the packet limit is {MAX_TRANSACTION_SIZE}")
            }
            Self::UnknownConfigBits(mask) => {
                write!(f, "unknown v1 config mask bits {mask:#07b}")
            }
            Self::PartialPriorityFee(mask) => {
                write!(f, "partial priority-fee config bits {mask:#07b}")
            }
            Self::ZeroSignatures => write!(f, "a v1 message requires at least one signer"),
            Self::TooManySignatures(signers) => {
                write!(f, "a v1 message allows at most {MAX_SIGNATURES} signers, got {signers}")
            }
            Self::TooManyInstructions(instructions) => {
                write!(f, "a v1 message allows at most {MAX_INSTRUCTIONS} instructions, got {instructions}")
            }
            Self::TooManyAddresses(addresses) => {
                write!(f, "a v1 message allows at most {MAX_ADDRESSES} addresses, got {addresses}")
            }
            Self::ReadonlySignedNotBelowSigners { readonly, signers } => {
                write!(f, "{readonly} readonly signers is not below {signers} required signers")
            }
            Self::NotEnoughAddresses { addresses, needed } => {
                write!(f, "{addresses} addresses cannot cover the {needed} its header requires")
            }
            Self::DuplicateAddress(index) => {
                write!(f, "address {index} repeats an earlier address")
            }
            Self::ProgramIndexOutOfRange {
                instruction,
                index,
                addresses,
            } => {
                write!(f, "instruction {instruction} names program index {index} of {addresses} addresses")
            }
            Self::AccountIndexOutOfRange {
                instruction,
                index,
                addresses,
            } => {
                write!(f, "instruction {instruction} names account index {index} of {addresses} addresses")
            }
            Self::TrailingBytes { expected, len } => {
                write!(f, "v1 transaction has {len} bytes, its message and signatures end at {expected}")
            }
        }
    }
}

impl std::error::Error for V1Error {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    const V1_BUY: &[u8] = include_bytes!("../../tests/fixtures/helius/palletswastaken-v1-buy.bin");

    const V1_BUY_SIGNATURE: &str =
        "26Z2HJ5bsxBpkBJ6Hce2r93J8Euzq1JWfG2C9dhhbgdh7FXmwPhKHmpq4FjBMtdVtbQngiRYdL3zJbiYk8yH9NCM";

    fn v1_buy_signature() -> [u8; SIGNATURE_SIZE] {
        *Signature::from_str(V1_BUY_SIGNATURE)
            .expect("the on-chain signature is base58")
            .as_array()
    }

    #[test]
    fn the_real_v1_buy_exposes_its_keys_instructions_and_signature() {
        let message = parse(V1_BUY).expect("the real v1 wire parses");
        assert_eq!(message.header().num_required_signatures, 1);
        assert_eq!(message.header().num_readonly_unsigned_accounts, 12);
        assert_eq!(message.addresses().len(), 23);
        assert_eq!(
            Pubkey::new_from_array(*message.addresses()[0]),
            Pubkey::from_str("6AhH7XGofKCU3NGrYNGA8DFmFdw7CtY34CzfTs3u99sm").unwrap()
        );
        assert_eq!(message.instructions().len(), 3);
        assert_eq!(message.instructions()[1].data[0], 0x00);
        assert_eq!(
            u64::from_le_bytes(message.instructions()[1].data[1..9].try_into().unwrap()),
            2_970_000_000
        );
        assert_eq!(message.signature(), Some(v1_buy_signature()));
    }

    #[test]
    fn a_truncated_v1_message_is_reported_not_read_past_the_end() {
        assert!(matches!(parse(&[]), Err(V1Error::TooShort { .. })));
        assert!(matches!(parse(&V1_BUY[..20]), Err(V1Error::TooShort { .. })));
        assert!(matches!(
            parse(&V1_BUY[..V1_BUY.len() - 1]),
            Err(V1Error::TooShort { .. })
        ));
    }

    #[test]
    fn a_message_with_unknown_config_bits_is_rejected() {
        let mut wire = V1_BUY.to_vec();
        // The mask sits behind the prefix and the three header bytes, LE.
        wire[4] = 0x20;
        assert!(matches!(
            parse(&wire),
            Err(V1Error::UnknownConfigBits(0x20))
        ));
    }

    #[test]
    fn a_half_priority_fee_pair_is_rejected() {
        let mut wire = V1_BUY.to_vec();
        wire[4] = 0x01;
        assert!(matches!(
            parse(&wire),
            Err(V1Error::PartialPriorityFee(0x01))
        ));
    }

    #[test]
    fn a_non_v1_prefix_is_rejected() {
        assert!(matches!(parse(&[0x80, 0, 0]), Err(V1Error::NotV1(0x80))));
    }
}
