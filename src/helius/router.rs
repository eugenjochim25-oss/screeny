// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! The router fallback: a copy for a swap no native venue builder knows.
//!
//! The native path decodes the target's swap into a pool and builds the same
//! swap against the cached pool state. That needs a top-level instruction of a
//! known venue. An aggregator route, a swap nested in a CPI call or an unknown
//! program has neither, and a preconfirmation frame of a version 1 transaction
//! has no swap instruction at all: those targets are only known from their
//! token balances.
//!
//! For them the copy is priced and built by the swap routers the engine already
//! uses for its own swaps (Jupiter, Raptor), and the result is submitted exactly
//! like a native copy: the Sender instructions lead, the copy is signed against
//! the cached blockhash and sent through [`super::sender::HeliusSenderClient`].
//!
//! The fallback is not on the zero-RPC budget. A quote and a build are two HTTP
//! round trips, so it gets its own deadline and its own kill-switch budget, and
//! it only starts when the native path could not build a copy at all.

use std::collections::HashMap;

use async_trait::async_trait;

use crate::chains::solana::solana_compute_budget_interface as compute_budget;
use crate::chains::solana::solana_packet::PACKET_DATA_SIZE;
use crate::chains::solana::solana_sdk::hash::Hash;
use crate::chains::solana::solana_sdk::instruction::{CompiledInstruction, Instruction};
use crate::chains::solana::solana_sdk::message::v0::Message as MessageV0;
use crate::chains::solana::solana_sdk::message::VersionedMessage;
use crate::chains::solana::solana_sdk::pubkey::Pubkey;
use crate::chains::solana::solana_sdk::transaction::VersionedTransaction;

use super::decoder::{DexKind, Side};

/// How long a routed copy may take for its quote and its build.
///
/// A router answers in a few hundred milliseconds and retries on a rate limit;
/// three seconds leaves room for one retry and still lands the copy inside a
/// handful of slots.
pub const ROUTE_BUDGET_MS: u64 = 3_000;

/// One swap to price and build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteRequest {
    /// Whether the copy buys or sells the token.
    pub side: Side,
    /// The token swapped against SOL.
    pub mint: Pubkey,
    /// The lamports to spend on a buy, or the token units to sell on a sell.
    pub amount: u64,
    /// The slippage tolerance, in basis points.
    pub slippage_bps: u16,
}

/// The venue a position bought through the routers is recorded under, for the
/// exit's compute budget.
pub fn routed_dex() -> DexKind {
    DexKind::Router
}

/// A swap a router built: the unsigned transaction, with the token amount the
/// route promises at worst.
///
/// A buy's position is recorded with `min_out`, never with the quoted output:
/// the amount the position may be sold for is the amount it is guaranteed to
/// have received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Routed {
    /// The unsigned transaction, compiled around the owner as fee payer and
    /// only signer.
    pub transaction: VersionedTransaction,
    /// The route's minimum output, in the output mint's base units.
    pub min_out: u64,
    /// The output the route quoted, in the output mint's base units.
    pub expected_out: u64,
}

/// Prices and builds a routed swap as an unsigned transaction with `owner` as
/// its fee payer and only signer.
///
/// The seam is a trait so the engine can be exercised without a router on the
/// network; the production builder is [`SwapRouters`].
#[async_trait]
pub trait RouteBuilder: Send + Sync {
    /// The transaction, or why no router could build it.
    async fn build(&self, request: &RouteRequest, owner: &Pubkey) -> Result<Routed, String>;
}

/// The production builder: the enabled Solana swap routers of the registry, in
/// their configured order, until one of them builds the swap.
pub struct SwapRouters;

#[async_trait]
impl RouteBuilder for SwapRouters {
    async fn build(&self, request: &RouteRequest, owner: &Pubkey) -> Result<Routed, String> {
        let registry = crate::swaps::try_get_registry()
            .ok_or_else(|| "no swap router is configured".to_owned())?;
        let wsol = super::consumer::wsol_mint()?;
        let (input_mint, output_mint) = match request.side {
            Side::Buy => (wsol.to_string(), request.mint.to_string()),
            Side::Sell => (request.mint.to_string(), wsol.to_string()),
        };
        let quote_request = crate::swaps::QuoteRequest {
            chain: crate::chains::ChainId::Solana,
            input_mint,
            output_mint,
            input_amount: crate::chains::RawAmount::new(u128::from(request.amount)),
            wallet_address: owner.to_string(),
            slippage_pct: f64::from(request.slippage_bps) / 100.0,
            swap_mode: crate::swaps::SwapMode::ExactIn,
            exclude_dexes: None,
        };

        let mut last = String::from("no swap router is enabled");
        for router in registry.enabled_routers_for(crate::chains::ChainId::Solana) {
            let quote = match router.get_quote(&quote_request).await {
                Ok(quote) => quote,
                Err(error) => {
                    last = format!("{} quoted no route: {error}", router.name());
                    continue;
                }
            };
            let built = router
                .build_for_simulation(&quote, &owner.to_string())
                .await
                .map_err(|error| format!("{} built no transaction: {error}", router.name()))
                .and_then(|bytes| {
                    bincode::deserialize::<VersionedTransaction>(&bytes).map_err(|error| {
                        format!("{} built an unreadable transaction: {error}", router.name())
                    })
                });
            match built {
                Ok(transaction) => {
                    let min_out = u64::try_from(quote.minimum_output_amount.raw())
                        .map_err(|_| "the route's minimum output does not fit".to_owned())?;
                    let expected_out = u64::try_from(quote.output_amount.raw())
                        .map_err(|_| "the route's expected output does not fit".to_owned())?;
                    return Ok(Routed {
                        transaction,
                        min_out,
                        expected_out,
                    });
                }
                Err(error) => last = error,
            }
        }
        Err(last)
    }
}

/// The addresses a transaction's lookup tables load, by table account.
pub type LoadedTables = HashMap<Pubkey, Vec<Pubkey>>;

/// The addresses each lookup table of `tables` holds, for [`with_leading`].
pub fn loaded_tables(
    tables: &[std::sync::Arc<
        crate::chains::solana::solana_sdk::message::AddressLookupTableAccount,
    >],
) -> LoadedTables {
    tables
        .iter()
        .map(|table| (table.key, table.addresses.clone()))
        .collect()
}

/// Where a key sits in a transaction's account list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placement {
    /// A static key the router's message already carries.
    Static(usize),
    /// An address a lookup table loads; the index counts the static keys.
    Loaded(u8),
    /// A static key to insert at the end of its block.
    Insert { at: u8, readonly: bool },
}

/// The layout of a message's static keys: signers, then the accounts that are
/// not signers, each block with its writable keys first.
#[derive(Debug, Clone, Copy)]
struct Layout {
    signers: u8,
    readonly_signers: u8,
    readonly_non_signers: u8,
    static_count: u8,
}

impl Layout {
    /// Whether the static key at `index` may be written.
    fn is_writable(self, index: usize) -> bool {
        let index = index as u8;
        if index < self.signers {
            index < self.signers - self.readonly_signers
        } else {
            index < self.static_count - self.readonly_non_signers
        }
    }
}

fn place(
    layout: Layout,
    keys: &[Pubkey],
    loaded_writable: &[Pubkey],
    loaded_readonly: &[Pubkey],
    key: Pubkey,
    writable: bool,
) -> Placement {
    if let Some(index) = keys.iter().position(|candidate| *candidate == key) {
        return Placement::Static(index);
    }
    let static_count = layout.static_count;
    let loaded = |position: usize| -> u8 {
        u8::try_from(position).expect("a transaction loads fewer than 256 addresses")
    };
    if let Some(index) = loaded_writable
        .iter()
        .position(|candidate| *candidate == key)
    {
        return Placement::Loaded(static_count + loaded(index));
    }
    if let Some(index) = loaded_readonly
        .iter()
        .position(|candidate| *candidate == key)
    {
        return Placement::Loaded(static_count + loaded(loaded_writable.len()) + loaded(index));
    }
    Placement::Insert {
        at: if writable {
            static_count - layout.readonly_non_signers
        } else {
            static_count
        },
        readonly: !writable,
    }
}

/// Move every index from `at` on one up: an inserted static key pushes the
/// static key that held its position and every index after it, including every
/// loaded address behind the static block.
fn shift(instructions: &mut [CompiledInstruction], at: u8) -> Result<(), String> {
    let moved = |index: u8| -> Result<u8, String> {
        if index < at {
            return Ok(index);
        }
        index
            .checked_add(1)
            .ok_or_else(|| "the routed copy names too many accounts".to_owned())
    };
    for instruction in instructions {
        instruction.program_id_index = moved(instruction.program_id_index)?;
        for index in instruction.accounts.iter_mut() {
            *index = moved(*index)?;
        }
    }
    Ok(())
}

/// Put `lead` in front of a transaction a router built.
///
/// The router's message is kept, with its lookup tables: expanded to a legacy
/// message it would usually be too large for a packet. The leading instructions
/// need keys the router's message may not carry — the compute budget program,
/// the system program and the tip account — so each missing key is inserted
/// into the static keys at the end of the block its role belongs to, and every
/// index from there on moves by one. An address a lookup table already loads is
/// used through that table, because a transaction that lists a key twice is
/// rejected.
///
/// The router's own compute budget is dropped: the copy's fixed budget leads
/// and a second price would be ignored anyway. The result is unsigned, with one
/// signature slot for `payer`, whose key the router must have made the fee
/// payer.
pub fn with_leading(
    transaction: &VersionedTransaction,
    lead: &[Instruction],
    payer: Pubkey,
    blockhash: Hash,
    loaded: &LoadedTables,
) -> Result<VersionedTransaction, String> {
    let mut message: MessageV0 = match &transaction.message {
        VersionedMessage::V0(message) => message.clone(),
        VersionedMessage::Legacy(message) => MessageV0 {
            header: message.header,
            account_keys: message.account_keys.to_vec(),
            recent_blockhash: message.recent_blockhash,
            instructions: message.instructions.clone(),
            address_table_lookups: Vec::new(),
        },
    };
    let mut layout = Layout {
        signers: message.header.num_required_signatures,
        readonly_signers: message.header.num_readonly_signed_accounts,
        readonly_non_signers: message.header.num_readonly_unsigned_accounts,
        static_count: u8::try_from(message.account_keys.len())
            .map_err(|_| "the router's transaction names too many accounts".to_owned())?,
    };
    if layout.signers != 1 {
        return Err(format!(
            "the router's transaction asks for {} signatures; a copy is signed by one wallet",
            layout.signers
        ));
    }

    let mut keys: Vec<Pubkey> = message.account_keys.to_vec();
    if keys.first() != Some(&payer) {
        return Err("the router built the transaction for another fee payer".to_owned());
    }

    // What the lookup tables load, in the order the runtime appends them
    // behind the static keys: the writable addresses, then the read-only ones.
    let mut loaded_writable: Vec<Pubkey> = Vec::new();
    let mut loaded_readonly: Vec<Pubkey> = Vec::new();
    for lookup in &message.address_table_lookups {
        let addresses = loaded
            .get(&lookup.account_key)
            .ok_or_else(|| format!("lookup table {} is not available", lookup.account_key))?;
        for index in &lookup.writable_indexes {
            loaded_writable.push(addresses.get(usize::from(*index)).copied().ok_or_else(|| {
                format!(
                    "lookup table {} holds no address {index}",
                    lookup.account_key
                )
            })?);
        }
        for index in &lookup.readonly_indexes {
            loaded_readonly.push(addresses.get(usize::from(*index)).copied().ok_or_else(|| {
                format!(
                    "lookup table {} holds no address {index}",
                    lookup.account_key
                )
            })?);
        }
    }

    // The router's instructions, without its compute budget.
    let budget = compute_budget::id();
    let mut rest: Vec<CompiledInstruction> = Vec::with_capacity(message.instructions.len());
    for instruction in &message.instructions {
        let program = match usize::from(instruction.program_id_index) {
            index if index < keys.len() => Some(keys[index]),
            index => match index - keys.len() {
                position if position < loaded_writable.len() => Some(loaded_writable[position]),
                position if position < loaded_writable.len() + loaded_readonly.len() => {
                    Some(loaded_readonly[position - loaded_writable.len()])
                }
                _ => None,
            },
        };
        if program != Some(budget) {
            rest.push(instruction.clone());
        }
    }

    let mut lead_compiled: Vec<CompiledInstruction> = Vec::with_capacity(lead.len());
    let mut index_of = |key: Pubkey, writable: bool| -> Result<u8, String> {
        match place(
            layout,
            &keys,
            &loaded_writable,
            &loaded_readonly,
            key,
            writable,
        ) {
            Placement::Static(index) => {
                if writable && !layout.is_writable(index) {
                    Err(format!(
                        "{key} is a read-only account of the router's transaction"
                    ))
                } else {
                    Ok(index as u8)
                }
            }
            Placement::Loaded(index) => Ok(index),
            Placement::Insert { at, readonly } => {
                shift(&mut rest, at)?;
                keys.insert(usize::from(at), key);
                layout.static_count += 1;
                if readonly {
                    layout.readonly_non_signers += 1;
                }
                Ok(at)
            }
        }
    };
    for instruction in lead {
        // The copy is signed by the payer alone, so nothing else may be asked
        // to sign.
        for meta in &instruction.accounts {
            if meta.is_signer && meta.pubkey != payer {
                return Err(format!(
                    "a leading instruction asks {} to sign; the copy is signed by {payer}",
                    meta.pubkey
                ));
            }
        }
        // Every key is placed before any instruction is compiled: an inserted
        // key moves the index of every key behind it, including the ones this
        // very instruction has already resolved.
        index_of(instruction.program_id, false)?;
        for meta in &instruction.accounts {
            index_of(meta.pubkey, meta.is_writable)?;
        }
    }
    for instruction in lead {
        let program_id_index = index_of(instruction.program_id, false)?;
        let mut accounts: Vec<u8> = Vec::with_capacity(instruction.accounts.len());
        for meta in &instruction.accounts {
            accounts.push(index_of(meta.pubkey, meta.is_writable)?);
        }
        lead_compiled.push(CompiledInstruction {
            program_id_index,
            accounts,
            data: instruction.data.clone(),
        });
    }

    lead_compiled.append(&mut rest);
    message.instructions = lead_compiled;
    message.account_keys = keys.into_iter().collect();
    message.header.num_readonly_unsigned_accounts = layout.readonly_non_signers;
    message.recent_blockhash = blockhash;

    let unsigned = VersionedTransaction {
        signatures: vec![Default::default()],
        message: VersionedMessage::V0(message),
    };
    let wire = bincode::serialize(&unsigned)
        .map_err(|error| format!("the routed copy cannot be serialized: {error}"))?;
    if wire.len() > PACKET_DATA_SIZE {
        return Err("the routed copy does not fit a packet".to_owned());
    }
    Ok(unsigned)
}

#[cfg(test)]
mod tests;
