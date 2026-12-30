// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Decoding a target transaction into the one fact the copy needs: *which* token,
//! *which* pool, and *which* direction.
//!
//! Two paths exist because the streams carry different amounts of information:
//!
//! * **Fast path** — a preconfirmation or preprocessed frame holds the raw wire
//!   transaction and nothing else. The top-level instructions are read directly
//!   against the discriminators of the native venues the swap engine already
//!   builds for, so the copy is decided without a single RPC call.
//! * **Router fallback** — a target that swaps through an aggregator (Jupiter,
//!   Trojan, Axiom, Photon) exposes one CPI; the top-level instructions name no
//!   mint. The reconciliation stream's `meta` does: the token balance deltas of
//!   the target wallet say which mint moved and in which direction, and that is
//!   enough to mirror the trade through a native pool.
//!
//! Versioned transactions with address lookup tables are resolved from an
//! in-memory [`AltCache`]. A table is fetched once, with a tight timeout, and
//! then only again when a message indexes past what the cache holds: the
//! platform extended it. After that the path is zero-RPC, exactly like a
//! static message.

use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use serde_json::json;

use crate::chains::solana::constants::{
    AXIOM_ROUTER_PROGRAM_ID, METEORA_DAMM_PROGRAM_ID, METEORA_DBC_PROGRAM_ID,
    ORCA_WHIRLPOOL_PROGRAM_ID, PUMP_FUN_AMM_PROGRAM_ID, PUMP_FUN_LEGACY_PROGRAM_ID,
    PUMP_ROUTING_PROGRAM_ID, RAYDIUM_CPMM_PROGRAM_ID, RAYDIUM_LEGACY_AMM_PROGRAM_ID, SOL_MINT,
};
use crate::chains::solana::solana_compute_budget_interface as compute_budget;
use crate::chains::solana::solana_sdk::address_lookup_table::program as alt_program;
use crate::chains::solana::solana_sdk::address_lookup_table::state::AddressLookupTable;
use crate::chains::solana::solana_sdk::instruction::CompiledInstruction;
use crate::chains::solana::solana_sdk::message::{
    v0::{self, MessageAddressTableLookup},
    AddressLookupTableAccount, VersionedMessage,
};
use crate::chains::solana::solana_sdk::pubkey::Pubkey;
use crate::chains::solana::spl_associated_token_account::get_associated_token_address_with_program_id;
use crate::chains::solana::swaps::direct::venues::pumpfun_legacy;

use super::caches::rpc_call;
use super::frame::{self, PreconfStatus, SIGNATURE_LEN};
use super::multihop;
use super::stream::{CopySignal, SignalSource, TxMeta};

/// `sha256("global:buy")[..8]` on the legacy pump programme.
const PUMP_BUY: [u8; 8] = [102, 6, 61, 18, 1, 218, 235, 234];
/// `sha256("global:buy_exact_sol_in")[..8]` on the legacy pump programme.
const PUMP_BUY_EXACT_SOL_IN: [u8; 8] = [56, 252, 116, 8, 158, 223, 205, 95];
/// `sha256("global:buy_exact_quote_in_v3")[..8]` on the legacy pump programme.
/// The v3 family indexes its accounts differently from `buy_exact_sol_in`, and
/// a delivery has to prove the transaction succeeded before it is copied.
const PUMP_BUY_EXACT_QUOTE_IN_V3: [u8; 8] = [0xe1, 0xf7, 0x50, 0x1e, 0xd5, 0xb3, 0x84, 0x88];
/// `sha256("global:sell")[..8]`; identical on pump legacy and pump-swap.
const PUMP_SELL: [u8; 8] = [51, 230, 133, 164, 1, 127, 131, 173];
/// `sha256("global:buy_exact_quote_in")[..8]` on pump-swap.
const PUMP_AMM_BUY_EXACT_QUOTE_IN: [u8; 8] = [0xc6, 0x2e, 0x15, 0x52, 0xb4, 0xd9, 0xe8, 0x70];
/// `sha256("global:swap")[..8]`, shared by Meteora DBC/DAMM and Orca.
const ANCHOR_SWAP: [u8; 8] = [248, 198, 158, 145, 225, 117, 135, 200];
/// AMM v4 predates Anchor: `swapBaseIn` is a one-byte tag.
const RAYDIUM_SWAP_BASE_IN: u8 = 9;
/// `sha256("global:swap_base_input")[..8]` on Raydium CPMM.
const RAYDIUM_CPMM_SWAP_BASE_INPUT: [u8; 8] = [0x8f, 0xbe, 0x5a, 0xda, 0xc4, 0x1e, 0x33, 0xde];
/// Axiom's router is not Anchor: a one-byte tag leads, and `0x00` is the buy.
/// The next two little-endian u64 are the SOL amount in and the token minimum
/// out.
const AXIOM_BUY: u8 = 0x00;
/// `sha256("global:create_coin_and_buy_jupiter_bonding_curve")[..8]` on
/// pump.fun's routing programme.
const PUMP_ROUTING_CREATE_AND_BUY: [u8; 8] = [0x7e, 0x9c, 0xb6, 0x0d, 0xc8, 0xb5, 0xc5, 0x9e];

/// How many lookup tables the cache keeps. A busy meme wallet uses a handful;
/// the bound only stops a pathological stream from growing the map forever.
const ALT_CACHE_CAPACITY: usize = 512;

/// The venues the copy path can mirror without a quote provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DexKind {
    /// The original pump.fun bonding curve.
    PumpFunLegacy,
    /// Pump-swap, the pump.fun AMM.
    PumpSwapAmm,
    /// Raydium AMM v4.
    RaydiumAmmV4,
    /// Meteora dynamic bonding curve.
    MeteoraDbc,
    /// Orca Whirlpool.
    OrcaWhirlpool,
    /// Raydium CPMM.
    RaydiumCpmm,
    /// Meteora DAMM.
    MeteoraDamm,
    /// Axiom Trade's router. Its swap instruction names the SOL amount and the
    /// token minimum itself, so it is decoded from the wire like a native venue.
    Axiom,
    /// An aggregator or bot router. The mint comes from `meta`, not the message.
    Router,
}

impl DexKind {
    /// The identifier used in telemetry.
    pub fn id(self) -> &'static str {
        match self {
            Self::PumpFunLegacy => "pump_fun_legacy",
            Self::PumpSwapAmm => "pump_swap_amm",
            Self::RaydiumAmmV4 => "raydium_amm_v4",
            Self::MeteoraDbc => "meteora_dbc",
            Self::OrcaWhirlpool => "orca_whirlpool",
            Self::RaydiumCpmm => "raydium_cpmm",
            Self::MeteoraDamm => "meteora_damm",
            Self::Axiom => "axiom",
            Self::Router => "router",
        }
    }

    /// The venue a programme id belongs to.
    pub fn from_program(program: &Pubkey) -> Option<Self> {
        let known = [
            (PUMP_FUN_LEGACY_PROGRAM_ID, Self::PumpFunLegacy),
            (PUMP_FUN_AMM_PROGRAM_ID, Self::PumpSwapAmm),
            (RAYDIUM_LEGACY_AMM_PROGRAM_ID, Self::RaydiumAmmV4),
            (METEORA_DBC_PROGRAM_ID, Self::MeteoraDbc),
            (ORCA_WHIRLPOOL_PROGRAM_ID, Self::OrcaWhirlpool),
            (RAYDIUM_CPMM_PROGRAM_ID, Self::RaydiumCpmm),
            (METEORA_DAMM_PROGRAM_ID, Self::MeteoraDamm),
            (AXIOM_ROUTER_PROGRAM_ID, Self::Axiom),
        ];
        known
            .into_iter()
            .find(|(id, _)| {
                Pubkey::from_str(id)
                    .map(|key| &key == program)
                    .unwrap_or(false)
            })
            .map(|(_, dex)| dex)
    }

    /// A fixed compute-unit budget, so no simulation is needed on the hot path.
    pub fn compute_units(self) -> u32 {
        match self {
            Self::PumpFunLegacy => 110_000,
            Self::PumpSwapAmm | Self::RaydiumAmmV4 => 150_000,
            Self::MeteoraDbc | Self::RaydiumCpmm => 180_000,
            Self::OrcaWhirlpool | Self::MeteoraDamm | Self::Axiom | Self::Router => 200_000,
        }
    }
}

/// Which way the target traded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// SOL in, token out.
    Buy,
    /// Token in, SOL out.
    Sell,
}

impl Side {
    /// The identifier used in telemetry and logs.
    pub fn id(self) -> &'static str {
        match self {
            Self::Buy => "buy",
            Self::Sell => "sell",
        }
    }
}

/// Everything the executor needs, derived from the target transaction alone.
#[derive(Debug, Clone)]
pub struct CopySwapIntent {
    /// The target signature, for dedupe and reconciliation.
    pub signature: [u8; SIGNATURE_LEN],
    /// The wallet that traded.
    pub wallet: Pubkey,
    /// The venue the instruction came from.
    pub dex: DexKind,
    /// The pool account, when the instruction names one.
    pub pool: Option<Pubkey>,
    /// The token that is not wrapped SOL, when the instruction names it. A router
    /// swap leaves this `None`; the caller resolves it against the pool.
    pub mint: Option<Pubkey>,
    /// The direction.
    pub side: Side,
    /// The SOL the target spent or expected, in lamports, when known.
    pub sol_amount: Option<u64>,
    /// The token amount the target moved, when known.
    pub token_amount: Option<u64>,
    /// The slot the signal carried, when it carried one.
    pub target_slot: Option<u64>,
    /// Which stream produced it.
    pub source: SignalSource,
    /// Whether the intent came from `meta` rather than from the instructions.
    pub via_meta: bool,
    /// The venues of a multi-hop router swap, when the instruction is one the
    /// copy path rebuilds itself.
    pub route: Option<multihop::MultiHopRoute>,
}

impl CopySwapIntent {
    /// Build the intent skeleton for a decoded instruction.
    fn new(
        signal: &CopySignal,
        wallet: Pubkey,
        dex: DexKind,
        pool: Option<Pubkey>,
        side: Side,
    ) -> Self {
        Self {
            signature: signal.signature,
            wallet,
            dex,
            pool,
            mint: None,
            side,
            sol_amount: None,
            token_amount: None,
            target_slot: signal.slot,
            source: signal.source,
            via_meta: false,
            route: None,
        }
    }
}

/// What the decoder made of a signal.
#[derive(Debug, Clone)]
pub enum DecodeOutcome {
    /// An executable copy.
    Intent(Box<CopySwapIntent>),
    /// Nothing to copy, with the reason for telemetry. This is the normal outcome
    /// for a target that did something other than swap.
    Undecodable(String),
    /// A versioned message used a lookup table that is not cached yet. The table
    /// fetch was started; the next delivery of this signature can be decoded.
    AltPending(String),
}

/// An in-memory cache of resolved address lookup tables.
///
/// A v0 transaction names its tables by key and its accounts by index; without
/// the table contents the instruction cannot be attributed to a wallet. The cache
/// makes that a one-time cost per table.
#[derive(Debug)]
pub struct AltCache {
    tables: DashMap<Pubkey, Arc<AddressLookupTableAccount>>,
    capacity: usize,
}

impl AltCache {
    /// An empty cache.
    pub fn new(capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            tables: DashMap::new(),
            capacity: capacity.max(1),
        })
    }

    /// The cache the copy path uses by default.
    pub fn shared() -> Arc<Self> {
        AltCache::new(ALT_CACHE_CAPACITY)
    }

    /// A table already resolved.
    pub fn get(&self, key: &Pubkey) -> Option<Arc<AddressLookupTableAccount>> {
        self.tables.get(key).map(|entry| Arc::clone(&entry))
    }

    /// Remember a table.
    pub fn insert(&self, table: AddressLookupTableAccount) {
        if self.tables.len() >= self.capacity {
            // The tables are immutable per deployment, so evicting the oldest is
            // harmless: the worst case is one more fetch.
            if let Some(key) = self.tables.iter().next().map(|entry| *entry.key()) {
                self.tables.remove(&key);
            }
        }
        self.tables.insert(table.key, Arc::new(table));
    }

    /// Forget a table, so the next message that names it reads it again.
    pub fn invalidate(&self, key: &Pubkey) {
        self.tables.remove(key);
    }

    /// How many tables are cached.
    pub fn len(&self) -> usize {
        self.tables.len()
    }

    /// Whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    /// Read one table by its key, and remember it.
    ///
    /// The multi-hop copy path asks for the tables it may build around before
    /// it has a message that names them.
    pub async fn fetch(
        &self,
        client: &reqwest::Client,
        rpc_url: &str,
        key: &Pubkey,
        timeout: Duration,
    ) -> Result<Arc<AddressLookupTableAccount>, String> {
        if let Some(cached) = self.get(key) {
            return Ok(cached);
        }
        let addresses = tokio::time::timeout(timeout, fetch_alt(client, rpc_url, key))
            .await
            .map_err(|_| format!("ALT {key} fetch timed out"))??;
        self.insert(AddressLookupTableAccount {
            key: *key,
            addresses,
        });
        self.get(key)
            .ok_or_else(|| format!("ALT {key} vanished from the cache"))
    }

    /// Resolve every lookup the message needs, fetching the missing tables once.
    ///
    /// The timeout is deliberately tight: this sits between the signal and the
    /// build, so a slow RPC must fail the copy fast rather than hold it.
    pub async fn resolve(
        &self,
        client: &reqwest::Client,
        rpc_url: &str,
        lookups: &[MessageAddressTableLookup],
        timeout: Duration,
    ) -> Result<Vec<Arc<AddressLookupTableAccount>>, String> {
        let mut resolved = Vec::with_capacity(lookups.len());
        for lookup in lookups {
            if let Some(cached) = self.get(&lookup.account_key) {
                resolved.push(cached);
                continue;
            }
            let table =
                tokio::time::timeout(timeout, fetch_alt(client, rpc_url, &lookup.account_key))
                    .await
                    .map_err(|_| format!("ALT {} fetch timed out", lookup.account_key))??;
            self.insert(AddressLookupTableAccount {
                key: lookup.account_key,
                addresses: table,
            });
            let cached = self
                .get(&lookup.account_key)
                .ok_or_else(|| format!("ALT {} vanished from the cache", lookup.account_key))?;
            resolved.push(cached);
        }
        Ok(resolved)
    }
}

/// Fetch one lookup table's addresses.
async fn fetch_alt(
    client: &reqwest::Client,
    rpc_url: &str,
    key: &Pubkey,
) -> Result<Vec<Pubkey>, String> {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "getAccountInfo",
        "params": [key.to_string(), {"encoding": "base64", "commitment": "confirmed"}],
    });
    let result = rpc_call(client, rpc_url, body).await?;
    let encoded = result
        .pointer("/value/data/0")
        .and_then(|value| value.as_str())
        .ok_or_else(|| format!("ALT {key} does not exist"))?;
    let bytes = decode_base64(encoded)?;
    let table = AddressLookupTable::deserialize(&bytes)
        .map_err(|error| format!("ALT {key} is malformed: {error}"))?;
    // An active table reports `u64::MAX`; anything else has been deactivated or
    // was never initialised, and using it would build an invalid message.
    if table.meta.deactivation_slot != u64::MAX {
        return Err(format!("ALT {key} is deactivated"));
    }
    Ok(table.addresses.to_vec())
}

fn decode_base64(encoded: &str) -> Result<Vec<u8>, String> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|error| format!("base64 decode failed: {error}"))
}

/// One instruction with its accounts already resolved to keys.
#[derive(Debug, Clone)]
struct FlatInstruction {
    program: Pubkey,
    accounts: Vec<Pubkey>,
    data: Vec<u8>,
}

/// Flatten a message into instructions whose accounts are keys.
///
/// A v0 message indexes accounts against its static keys and then against the
/// lookup tables in declaration order, writable entries before readonly ones.
fn flatten(
    message: &VersionedMessage,
    tables: &[Arc<AddressLookupTableAccount>],
) -> Result<Vec<FlatInstruction>, String> {
    let (static_keys, instructions, loaded) = match message {
        VersionedMessage::Legacy(message) => {
            (&message.account_keys, &message.instructions, Vec::new())
        }
        VersionedMessage::V0(message) => {
            let mut loaded: Vec<Pubkey> = Vec::new();
            for lookup in &message.address_table_lookups {
                let table = tables
                    .iter()
                    .find(|table| table.key == lookup.account_key)
                    .ok_or_else(|| format!("ALT {} was not resolved", lookup.account_key))?;
                for index in lookup
                    .writable_indexes
                    .iter()
                    .chain(&lookup.readonly_indexes)
                {
                    let address = table.addresses.get(usize::from(*index)).ok_or_else(|| {
                        format!("ALT {} has no address at index {index}", lookup.account_key)
                    })?;
                    loaded.push(*address);
                }
            }
            (&message.account_keys, &message.instructions, loaded)
        }
    };

    let key_at = |index: usize| -> Option<Pubkey> {
        if index < static_keys.len() {
            static_keys.get(index).copied()
        } else {
            loaded.get(index - static_keys.len()).copied()
        }
    };

    let mut flattened = Vec::with_capacity(instructions.len());
    for instruction in instructions {
        flattened.push(flat_instruction(instruction, &key_at)?);
    }
    Ok(flattened)
}

/// The tables a v0 message indexes past what `tables` holds. A trading platform
/// extends its lookup tables while the bot runs; a message that names one of
/// the new addresses cannot be read against the table as it was before.
fn extended_tables(
    message: &v0::Message,
    tables: &[Arc<AddressLookupTableAccount>],
) -> Vec<Pubkey> {
    message
        .address_table_lookups
        .iter()
        .filter(|lookup| {
            let highest = lookup
                .writable_indexes
                .iter()
                .chain(&lookup.readonly_indexes)
                .copied()
                .max()
                .map(usize::from)
                .unwrap_or(0);
            tables
                .iter()
                .filter(|table| table.key == lookup.account_key)
                .any(|table| highest >= table.addresses.len())
        })
        .map(|lookup| lookup.account_key)
        .collect()
}

fn flat_instruction(
    instruction: &CompiledInstruction,
    key_at: &dyn Fn(usize) -> Option<Pubkey>,
) -> Result<FlatInstruction, String> {
    let program = key_at(usize::from(instruction.program_id_index))
        .ok_or_else(|| "the instruction's programme index is out of range".to_owned())?;
    let mut accounts = Vec::with_capacity(instruction.accounts.len());
    for index in &instruction.accounts {
        accounts.push(
            key_at(usize::from(*index))
                .ok_or_else(|| "an instruction account index is out of range".to_owned())?,
        );
    }
    Ok(FlatInstruction {
        program,
        accounts,
        data: instruction.data.clone(),
    })
}

fn read_u64(data: &[u8], offset: usize) -> Option<u64> {
    let end = offset.checked_add(8)?;
    let slice = data.get(offset..end)?;
    Some(u64::from_le_bytes(slice.try_into().ok()?))
}

fn has_prefix(data: &[u8], prefix: &[u8]) -> bool {
    data.len() >= prefix.len() && data.starts_with(prefix)
}

/// Whether `account` is the wallet's wrapped-SOL token account under
/// `token_program`.
fn is_wsol_account(account: &Pubkey, owner: &Pubkey, token_program: &Pubkey) -> bool {
    let Ok(wsol) = Pubkey::from_str(SOL_MINT) else {
        return false;
    };
    get_associated_token_address_with_program_id(owner, &wsol, token_program) == *account
}

/// Whether the delivery proves the target transaction succeeded.
///
/// Only a Helius leader preconfirmation with `status == 1` and a LaserStream
/// notification whose meta carries no error are proofs. A BAM preconfirmation
/// may still fail, and a preprocessed frame carries no status at all.
fn signal_proves_success(signal: &CopySignal) -> bool {
    match signal.source {
        SignalSource::PreconfHelius => signal.status == Some(PreconfStatus::HeliusSuccess),
        SignalSource::LaserStream => signal.meta.as_ref().is_some_and(|meta| meta.err.is_none()),
        SignalSource::PreconfBam | SignalSource::Preprocessed => false,
    }
}

/// Whether the instruction is a pump.fun `buy_exact_quote_in_v3`.
fn is_pump_v3_buy(instruction: &FlatInstruction) -> bool {
    DexKind::from_program(&instruction.program) == Some(DexKind::PumpFunLegacy)
        && has_prefix(&instruction.data, &PUMP_BUY_EXACT_QUOTE_IN_V3)
}

/// Decode one instruction into an intent, if it is a swap the copy path knows.
///
/// `signers` are the accounts that sign the transaction, in message order. A
/// routed swap does not list its trader at a fixed index, so the wallet has to
/// be looked up among them.
fn intent_from_instruction(
    signal: &CopySignal,
    instruction: &FlatInstruction,
    signers: &[Pubkey],
) -> Option<CopySwapIntent> {
    let accounts = &instruction.accounts;
    let data = &instruction.data;

    if Pubkey::from_str(PUMP_ROUTING_PROGRAM_ID).is_ok_and(|routing| instruction.program == routing)
    {
        return create_and_buy_intent(signal, instruction, signers);
    }

    let dex = DexKind::from_program(&instruction.program)?;
    match dex {
        DexKind::PumpFunLegacy => {
            // The v3 family is a different account layout: [1] base mint,
            // [2] quote mint, [5] bonding curve, [8] user. Only a SOL-quoted
            // buy is copyable; anything else is not this venue's buy.
            if has_prefix(data, &PUMP_BUY_EXACT_QUOTE_IN_V3) {
                let mint = *accounts.get(1)?;
                let quote = *accounts.get(2)?;
                let pool = *accounts.get(5)?;
                let wallet = *accounts.get(8)?;
                if Pubkey::from_str(SOL_MINT).ok()? != quote {
                    return None;
                }
                let mut intent = CopySwapIntent::new(signal, wallet, dex, Some(pool), Side::Buy);
                intent.sol_amount = read_u64(data, 8);
                intent.token_amount = read_u64(data, 16);
                intent.mint = Some(mint);
                return Some(intent);
            }
            // [0] global, [1] fee recipient, [2] mint, [3] bonding curve,
            // [4] associated bonding curve, [5] user token account, [6] user.
            let mint = *accounts.get(2)?;
            let pool = *accounts.get(3)?;
            let wallet = *accounts.get(6)?;
            if has_prefix(data, &PUMP_SELL) {
                let mut intent = CopySwapIntent::new(signal, wallet, dex, Some(pool), Side::Sell);
                intent.token_amount = read_u64(data, 8);
                intent.mint = Some(mint);
                Some(intent)
            } else if has_prefix(data, &PUMP_BUY_EXACT_SOL_IN) {
                let mut intent = CopySwapIntent::new(signal, wallet, dex, Some(pool), Side::Buy);
                intent.sol_amount = read_u64(data, 8);
                intent.token_amount = read_u64(data, 16);
                intent.mint = Some(mint);
                Some(intent)
            } else if has_prefix(data, &PUMP_BUY) {
                // `buy(amount_tokens, max_sol_cost)`: the token amount leads.
                let mut intent = CopySwapIntent::new(signal, wallet, dex, Some(pool), Side::Buy);
                intent.token_amount = read_u64(data, 8);
                intent.sol_amount = read_u64(data, 16);
                intent.mint = Some(mint);
                Some(intent)
            } else {
                None
            }
        }
        DexKind::PumpSwapAmm => {
            // [0] pool, [1] user, [2] global config, [3] base mint, [4] quote mint.
            let pool = *accounts.first()?;
            let wallet = *accounts.get(1)?;
            let base_mint = *accounts.get(3)?;
            let quote_mint = *accounts.get(4)?;
            // Only a SOL-quoted pool is this path's trade: the amount in the
            // instruction is lamports there and nothing else.
            if Pubkey::from_str(SOL_MINT).ok()? != quote_mint {
                return None;
            }
            let (side, mint) = if has_prefix(data, &PUMP_SELL) {
                (Side::Sell, base_mint)
            } else if has_prefix(data, &PUMP_AMM_BUY_EXACT_QUOTE_IN) {
                (Side::Buy, base_mint)
            } else {
                return None;
            };
            let amount = read_u64(data, 8)?;
            let mut intent = CopySwapIntent::new(signal, wallet, dex, Some(pool), side);
            intent.mint = Some(mint);
            match side {
                Side::Buy => intent.sol_amount = Some(amount),
                Side::Sell => intent.token_amount = Some(amount),
            }
            Some(intent)
        }
        DexKind::RaydiumAmmV4 => {
            // [0] token program, [1] pool, [15] user source, [16] user dest,
            // [17] user owner.
            if data.first().copied()? != RAYDIUM_SWAP_BASE_IN {
                return None;
            }
            let token_program = *accounts.first()?;
            let pool = *accounts.get(1)?;
            let source = *accounts.get(15)?;
            let owner = *accounts.get(17)?;
            let side = if is_wsol_account(&source, &owner, &token_program) {
                Side::Buy
            } else {
                Side::Sell
            };
            let amount = read_u64(data, 1)?;
            let mut intent = CopySwapIntent::new(signal, owner, dex, Some(pool), side);
            // The instruction never names the mint; the pool resolves it.
            match side {
                Side::Buy => intent.sol_amount = Some(amount),
                Side::Sell => intent.token_amount = Some(amount),
            }
            Some(intent)
        }
        DexKind::MeteoraDbc => {
            // [2] pool, [3] user input, [4] user output, [7] base mint,
            // [8] quote mint, [9] owner, [10] base token program.
            if !has_prefix(data, &ANCHOR_SWAP) {
                return None;
            }
            let pool = *accounts.get(2)?;
            let input = *accounts.get(3)?;
            let base_mint = *accounts.get(7)?;
            let owner = *accounts.get(9)?;
            let base_token_program = *accounts.get(10)?;
            let side = if is_wsol_account(&input, &owner, &base_token_program) {
                Side::Buy
            } else {
                Side::Sell
            };
            let amount = read_u64(data, 8)?;
            let mut intent = CopySwapIntent::new(signal, owner, dex, Some(pool), side);
            intent.mint = Some(base_mint);
            match side {
                Side::Buy => intent.sol_amount = Some(amount),
                Side::Sell => intent.token_amount = Some(amount),
            }
            Some(intent)
        }
        DexKind::RaydiumCpmm => {
            if !has_prefix(data, &RAYDIUM_CPMM_SWAP_BASE_INPUT) {
                return None;
            }
            // CPMM: [0] payer, [1] amm config, [2] pool … the user source and
            // destination follow the vaults. Without the exact layout the
            // direction is not derivable, so the intent is deliberately left to
            // the meta path.
            None
        }
        DexKind::Axiom => {
            // Axiom's router names the trade directly: tag `0x00` is a buy,
            // then the SOL amount in and the token minimum out. Three account
            // layouts are read:
            //
            // * a multi-hop swap through pump.fun's AMM, whose venues are the
            //   route itself (see [`multihop`]);
            // * a routed swap from wrapped SOL into a pump.fun pool quoted in
            //   another token;
            // * a single-hop buy, whose mint is the account immediately before
            //   wrapped SOL, which Axiom lists after it. (The `degen_lotus`
            //   legacy buy carried the pair at [6]/[7]; the `palletswastaken`
            //   v1 buy inserts a route account and carries it at [7]/[8].)
            //
            // A single-hop buy lists the trading wallet at [0]; the other two
            // do not, so it is looked up among the signers.
            if data.first().copied()? != AXIOM_BUY || data.len() < 17 {
                return None;
            }
            let wsol = Pubkey::from_str(SOL_MINT).ok()?;
            let pump = Pubkey::from_str(PUMP_FUN_LEGACY_PROGRAM_ID).ok()?;

            // A multi-hop swap (measured on the DEV wallets on 2026-12-08 and
            // 2026-12-09) is rebuilt from its own account list: the venues in
            // order, the AMM's fixed accounts in front. The direction comes
            // from the route, not from the router's second field, which is not
            // the token amount here.
            for signer in signers {
                match multihop::read(accounts, signer) {
                    multihop::Chain::Buy(route) => {
                        let sol_amount = read_u64(data, 1).filter(|lamports| *lamports > 0)?;
                        let mut intent = CopySwapIntent::new(
                            signal,
                            *signer,
                            DexKind::Axiom,
                            None,
                            Side::Buy,
                        );
                        intent.mint = Some(route.target());
                        intent.sol_amount = Some(sol_amount);
                        intent.route = Some(route);
                        return Some(intent);
                    }
                    // The same route in the other direction, or one this path
                    // does not rebuild: nothing else may read it as a buy.
                    multihop::Chain::Unsupported(_) => return None,
                    multihop::Chain::NotAChain => {}
                }
            }

            // A routed swap runs from wrapped SOL through other pools into a
            // pump.fun pool quoted in another token (measured on the live
            // target on 2026-12-07): the pump hop follows the wSOL side and
            // names pump.fun's global account, the pool's mint and that quote
            // mint, and the trader is wherever the route lists the
            // transaction's signer. Only a buy is read from this layout, and
            // only with both amounts set — a sell runs the other way round and
            // carries no token minimum. The pool is quoted in something other
            // than SOL, so no native pool is named even when the token's
            // bonding curve is among the accounts; a quote in wrapped SOL is
            // the single-hop layout below.
            if let Some(pump_index) = accounts.iter().position(|account| *account == pump) {
                let global = Pubkey::find_program_address(&[b"global"], &pump).0;
                if accounts.get(pump_index + 1) == Some(&global) {
                    let mint = *accounts.get(pump_index + 2)?;
                    let quote = *accounts.get(pump_index + 3)?;
                    if quote != wsol {
                        let wsol_index = accounts.iter().position(|account| *account == wsol)?;
                        let sol_amount = read_u64(data, 1)?;
                        let token_amount = read_u64(data, 9)?;
                        let wallet = accounts
                            .iter()
                            .find(|account| signers.contains(account))
                            .copied()?;
                        if pump_index > wsol_index {
                            if sol_amount > 0
                                && token_amount > 0
                                && mint != wsol
                                && mint != wallet
                                && !is_known_program(&mint)
                            {
                                let mut intent = CopySwapIntent::new(
                                    signal,
                                    wallet,
                                    DexKind::Axiom,
                                    None,
                                    Side::Buy,
                                );
                                intent.mint = Some(mint);
                                intent.sol_amount = Some(sol_amount);
                                intent.token_amount = Some(token_amount);
                                return Some(intent);
                            }
                            return None;
                        }

                        // The pump hop comes first and wrapped SOL later: the
                        // route runs the other way round, or names nothing this
                        // path can price.
                        return None;
                    }
                }
            }

            let wsol_index = accounts.iter().position(|account| *account == wsol)?;
            let mint = *accounts.get(wsol_index.checked_sub(1)?)?;
            let wallet = *accounts.first()?;
            if mint == wsol || mint == wallet || is_known_program(&mint) {
                return None;
            }
            let curve = pumpfun_legacy::bonding_curve_address(&mint);
            let (dex, pool) = if accounts.contains(&pump) && accounts.contains(&curve) {
                (DexKind::PumpFunLegacy, Some(curve))
            } else {
                (dex, None)
            };
            let mut intent = CopySwapIntent::new(signal, wallet, dex, pool, Side::Buy);
            intent.mint = Some(mint);
            intent.sol_amount = read_u64(data, 1);
            intent.token_amount = read_u64(data, 9);
            Some(intent)
        }
        DexKind::OrcaWhirlpool | DexKind::MeteoraDamm | DexKind::Router => {
            // Recognised as a venue but not decoded natively yet: the meta path
            // (or the fallback quote provider) carries these.
            let _ = ANCHOR_SWAP;
            None
        }
    }
}

/// A create-and-buy on pump.fun's routing programme: the coin is created and
/// bought in one instruction.
///
/// The arguments are read in order — name, symbol and URI as length-prefixed
/// strings, the creator key, the SOL amount in, the token minimum out and seven
/// option bytes — and the list has to end exactly there. The coin is the mint
/// that signs its own creation, recognised by its bonding curve sitting two
/// accounts behind it; a route through other curves names their mints too, and
/// none of those sign. The creator named in the arguments is the wallet that
/// pays. The token minimum is about 98 % of what the creator received on chain,
/// so the entry premium guard reads the target's price about 2 % too high.
fn create_and_buy_intent(
    signal: &CopySignal,
    instruction: &FlatInstruction,
    signers: &[Pubkey],
) -> Option<CopySwapIntent> {
    let accounts = &instruction.accounts;
    let data = &instruction.data;
    if !has_prefix(data, &PUMP_ROUTING_CREATE_AND_BUY) {
        return None;
    }

    let mut offset = PUMP_ROUTING_CREATE_AND_BUY.len();
    for _ in 0..3 {
        let length = usize::try_from(u32::from_le_bytes(
            data.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
        ))
        .ok()?;
        offset = offset.checked_add(4)?.checked_add(length)?;
    }
    let creator = Pubkey::new_from_array(
        <[u8; 32]>::try_from(data.get(offset..offset.checked_add(32)?)?).ok()?,
    );
    offset = offset.checked_add(32)?;
    let sol_amount = read_u64(data, offset)?;
    let token_minimum = read_u64(data, offset.checked_add(8)?)?;
    // Seven option bytes close the list: 8 + 8 + 7.
    if data.len() != offset.checked_add(23)? {
        return None;
    }

    let pump = Pubkey::from_str(PUMP_FUN_LEGACY_PROGRAM_ID).ok()?;
    let pump_index = accounts.iter().position(|account| *account == pump)?;
    let global = Pubkey::find_program_address(&[b"global"], &pump).0;
    if accounts.get(pump_index + 1) != Some(&global) {
        return None;
    }

    let mut created: Option<Pubkey> = None;
    for index in 0..accounts.len().saturating_sub(2) {
        let mint = accounts[index];
        if !signers.contains(&mint) || created == Some(mint) {
            continue;
        }
        if pumpfun_legacy::bonding_curve_address(&mint) != accounts[index + 2] {
            continue;
        }
        if created.is_some() {
            // Two different mints sign and both sit on a curve: nothing says
            // which one this instruction creates.
            return None;
        }
        created = Some(mint);
    }
    let mint = created?;

    let wallet = accounts
        .iter()
        .find(|account| **account != mint && signers.contains(account))
        .copied()?;
    if creator != wallet || sol_amount == 0 || token_minimum == 0 {
        return None;
    }
    if mint == Pubkey::from_str(SOL_MINT).ok()? || is_known_program(&mint) {
        return None;
    }

    let mut intent = CopySwapIntent::new(signal, wallet, DexKind::Router, None, Side::Buy);
    intent.mint = Some(mint);
    intent.sol_amount = Some(sol_amount);
    intent.token_amount = Some(token_minimum);
    Some(intent)
}

/// Derive the intent from the transaction `meta` instead of its instructions.
///
/// Used for router/CPI swaps, for a stream that delivered no wire transaction,
/// and as the reconciliation path for a transaction the top-level decoder could
/// not attribute. The mint and the direction come from the target wallet's own
/// token balance deltas.
pub fn intent_from_meta(signal: &CopySignal, wallet: &Pubkey) -> Option<CopySwapIntent> {
    let meta = signal.meta.as_ref()?;
    if meta.err.is_some() {
        return None;
    }

    let wallet_text = wallet.to_string();
    let wsol = Pubkey::from_str(SOL_MINT).ok();
    let balances = |entries: &[super::stream::TokenBalance]| -> Vec<(String, u64)> {
        let mut totals: Vec<(String, u64)> = Vec::new();
        for entry in entries {
            if entry.owner.as_deref() != Some(wallet_text.as_str()) {
                continue;
            }
            match totals.iter_mut().find(|(mint, _)| mint == &entry.mint) {
                Some((_, total)) => *total = total.saturating_add(entry.amount),
                None => totals.push((entry.mint.clone(), entry.amount)),
            }
        }
        totals
    };

    let before = balances(&meta.pre_token_balances);
    let after = balances(&meta.post_token_balances);

    let mut best: Option<(String, i128)> = None;
    let mut mints: Vec<String> = before.iter().map(|(mint, _)| mint.clone()).collect();
    for (mint, _) in &after {
        if !mints.contains(mint) {
            mints.push(mint.clone());
        }
    }
    for mint in mints {
        if wsol
            .as_ref()
            .map(|wsol| wsol.to_string() == mint)
            .unwrap_or(false)
        {
            continue;
        }
        let pre = before
            .iter()
            .find(|(candidate, _)| candidate == &mint)
            .map(|(_, amount)| i128::from(*amount))
            .unwrap_or(0);
        let post = after
            .iter()
            .find(|(candidate, _)| candidate == &mint)
            .map(|(_, amount)| i128::from(*amount))
            .unwrap_or(0);
        let delta = post - pre;
        if delta == 0 {
            continue;
        }
        if best
            .as_ref()
            .map(|(_, current)| delta.abs() > current.abs())
            .unwrap_or(true)
        {
            best = Some((mint, delta));
        }
    }

    let (mint, delta) = best?;
    let mint = Pubkey::from_str(&mint).ok()?;
    let side = if delta > 0 { Side::Buy } else { Side::Sell };
    let mut intent = CopySwapIntent::new(signal, *wallet, DexKind::Router, None, side);
    intent.mint = Some(mint);
    intent.token_amount = Some(delta.unsigned_abs().min(u128::from(u64::MAX)) as u64);
    intent.via_meta = true;
    Some(intent)
}

/// The target decoder: message decoding plus lookup-table resolution.
#[derive(Debug, Clone)]
pub struct TargetDecoder {
    alts: Arc<AltCache>,
    rpc_url: String,
    alt_timeout: Duration,
    /// Built once: the HTTP client the lookup-table reads share.
    client: reqwest::Client,
}

impl TargetDecoder {
    /// A decoder that resolves lookup tables against `rpc_url`.
    pub fn new(alts: Arc<AltCache>, rpc_url: impl Into<String>, alt_timeout: Duration) -> Self {
        Self {
            alts,
            rpc_url: rpc_url.into(),
            alt_timeout,
            client: crate::net::client(),
        }
    }

    /// The lookup-table cache in use.
    pub fn alt_cache(&self) -> &Arc<AltCache> {
        &self.alts
    }

    /// Every lookup table the message names.
    async fn tables(
        &self,
        lookups: &[MessageAddressTableLookup],
    ) -> Result<Vec<Arc<AddressLookupTableAccount>>, String> {
        self.alts
            .resolve(&self.client, &self.rpc_url, lookups, self.alt_timeout)
            .await
    }

    /// Decode a signal.
    ///
    /// `wallets` are the watched wallets. They are used when the intent has to
    /// come from `meta` (a router swap, or a stream that delivered no wire
    /// transaction), because the wallet then cannot be read off an instruction.
    pub async fn decode(&self, signal: &CopySignal, wallets: &[Pubkey]) -> DecodeOutcome {
        if signal.wire.is_empty() {
            return self.meta_or_undecodable(
                signal,
                wallets,
                "the signal carries no wire transaction",
            );
        }

        let message = match frame::decode_wire(&signal.wire) {
            Ok(transaction) => transaction.message,
            // A v1 message cannot be decoded with this SDK. When the stream
            // carried `meta`, the trade is still copyable through it.
            Err(error) => return self.meta_or_undecodable(signal, wallets, &error.to_string()),
        };

        let signers: Vec<Pubkey> = message
            .static_account_keys()
            .iter()
            .take(usize::from(message.header().num_required_signatures))
            .copied()
            .collect();

        let mut instructions = match &message {
            VersionedMessage::Legacy(_) => match flatten(&message, &[]) {
                Ok(instructions) => instructions,
                Err(reason) => return DecodeOutcome::Undecodable(reason),
            },
            VersionedMessage::V0(v0) => {
                let tables = match self.tables(&v0.address_table_lookups).await {
                    Ok(tables) => tables,
                    Err(reason) => return self.alt_unavailable(signal, wallets, reason),
                };
                match flatten(&message, &tables) {
                    Ok(instructions) => instructions,
                    Err(reason) => {
                        // The cache holds a table as it was before the platform
                        // extended it. Read the table again and decode once more.
                        let stale = extended_tables(v0, &tables);
                        if stale.is_empty() {
                            return DecodeOutcome::Undecodable(reason);
                        }
                        for key in &stale {
                            self.alts.invalidate(key);
                        }
                        let again = match self.tables(&v0.address_table_lookups).await {
                            Ok(tables) => tables,
                            Err(refresh) => return self.alt_unavailable(signal, wallets, refresh),
                        };
                        match flatten(&message, &again) {
                            Ok(instructions) => instructions,
                            Err(_) => return DecodeOutcome::Undecodable(reason),
                        }
                    }
                }
            }
        };

        // The instructions every platform puts around a swap carry no trade of
        // their own. Drop them before scanning, so the scan steps over a compute
        // budget, a fee transfer or a token account instead of stopping at it.
        instructions.retain(|instruction| !is_companion(&instruction.program));

        if instructions.is_empty() {
            // Every instruction is a companion: a transfer, an approval, a fee.
            // No programme call is left that could swap, so `meta` — which sees
            // the balance move all the same — must not be read as a trade.
            return DecodeOutcome::Undecodable(
                "the transaction carries no instruction but companions".to_owned(),
            );
        }

        if let Some(intent) = instructions.iter().find_map(|instruction| {
            // A v3 buy is only copied from a delivery that proves the
            // transaction succeeded. Skipping it here leaves the signature
            // unclaimed, so a later status-bearing delivery can still copy it.
            if is_pump_v3_buy(instruction) && !signal_proves_success(signal) {
                return None;
            }
            intent_from_instruction(signal, instruction, &signers)
        }) {
            return DecodeOutcome::Intent(Box::new(intent));
        }

        // The only swap was a v3 buy on a delivery that proves nothing: report
        // the missing success proof rather than the generic venue miss, so the
        // skip is diagnosable and the signature stays unclaimed.
        if instructions.iter().any(is_pump_v3_buy) && !signal_proves_success(signal) {
            return DecodeOutcome::Undecodable(
                "a pump.fun v3 buy needs a status-bearing delivery".to_owned(),
            );
        }

        // No native venue instruction at the top level: either a router/CPI swap
        // or an unsupported venue. The meta path decides, when it is available.
        self.meta_or_undecodable(signal, wallets, "no swap instruction of a known venue")
    }

    /// A lookup table could not be read: the table miss only blocks the
    /// instruction path, so a reconciliation delivery can still be copied from
    /// its `meta`.
    fn alt_unavailable(
        &self,
        signal: &CopySignal,
        wallets: &[Pubkey],
        reason: String,
    ) -> DecodeOutcome {
        match self.meta_or_undecodable(signal, wallets, &reason) {
            DecodeOutcome::Undecodable(_) => DecodeOutcome::AltPending(reason),
            copied => copied,
        }
    }

    /// The intent `meta` implies, or the reason no swap was found.
    ///
    /// The watched wallets are tried first: a router swap moves the balances
    /// of several owners, and the copy belongs to the wallet a task follows —
    /// an intent for a pool or a vault is looked up for a wallet nobody copies.
    fn meta_or_undecodable(
        &self,
        signal: &CopySignal,
        wallets: &[Pubkey],
        reason: &str,
    ) -> DecodeOutcome {
        let owners = signal.meta.iter().flat_map(meta_owner_candidates);
        for wallet in wallets.iter().copied().chain(owners) {
            if let Some(intent) = intent_from_meta(signal, &wallet) {
                return DecodeOutcome::Intent(Box::new(intent));
            }
        }
        DecodeOutcome::Undecodable(reason.to_owned())
    }
}

/// Whether `address` is a programme this decoder knows. A token mint never is.
pub(crate) fn is_known_program(address: &Pubkey) -> bool {
    DexKind::from_program(address).is_some()
        || is_companion(address)
        || *address == alt_program::id()
}

/// The wallets that appear as token-account owners in `meta`, in first-seen
/// order. A transaction has one fee payer, but a router may involve several
/// owners; the copy only mirrors the owner whose balance actually moved.
fn meta_owner_candidates(meta: &TxMeta) -> Vec<Pubkey> {
    let mut owners: Vec<Pubkey> = Vec::new();
    for entry in meta
        .post_token_balances
        .iter()
        .chain(&meta.pre_token_balances)
    {
        if let Some(owner) = entry
            .owner
            .as_deref()
            .and_then(|text| Pubkey::from_str(text).ok())
        {
            if !owners.contains(&owner) {
                owners.push(owner);
            }
        }
    }
    owners
}

/// Whether `program` is one of the instructions every trading platform puts
/// around a swap. They carry no trade of their own, so the scan for the swap
/// steps over them: the compute budget, SOL transfers (a platform fee, a tip to
/// a block engine or to a submission network), token transfers and approvals,
/// and the creation of a token account.
fn is_companion(program: &Pubkey) -> bool {
    [
        compute_budget::id(),
        crate::chains::solana::solana_system_interface::program::id(),
        crate::chains::solana::spl_token::ID,
        crate::chains::solana::spl_token_2022::ID,
        crate::chains::solana::spl_associated_token_account::ID,
    ]
    .contains(program)
}

/// The address-lookup-table programme, exposed for callers that need to build a
/// table account from raw bytes (tests, tooling).
pub fn lookup_table_program_id() -> Pubkey {
    alt_program::id()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chains::solana::solana_compute_budget_interface::ComputeBudgetInstruction;
    use crate::chains::solana::solana_sdk::hash::Hash;
    use crate::chains::solana::solana_sdk::instruction::{AccountMeta, Instruction};
    use crate::chains::solana::solana_sdk::message::v0::Message as MessageV0;
    use crate::chains::solana::solana_sdk::message::{Message, MessageHeader};
    use crate::chains::solana::solana_sdk::signature::{Keypair, Signature, Signer};
    use crate::chains::solana::solana_sdk::transaction::{Transaction, VersionedTransaction};
    use crate::chains::solana::solana_system_interface::instruction as system_instruction;
    use crate::chains::solana::solana_system_interface::program as system_program;
    use crate::chains::solana::{spl_associated_token_account, spl_token, spl_token_2022};
    use crate::helius::frame::PreconfStatus;
    use crate::helius::test_support::rpc;
    use base64::Engine;
    use std::str::FromStr;

    fn key(seed: u8) -> Pubkey {
        Pubkey::new_from_array([seed; 32])
    }

    fn signal_for(transaction: &Transaction) -> CopySignal {
        let wire = bincode::serialize(transaction).expect("a signed transaction serialises");
        CopySignal {
            source: SignalSource::Preprocessed,
            slot: Some(42),
            tx_index: Some(3),
            signature: transaction.signatures[0].as_ref().try_into().unwrap(),
            wire,
            received_at: std::time::Instant::now(),
            status: None,
            meta: None,
        }
    }

    fn build(intent: Instruction) -> Transaction {
        let payer = Keypair::new();
        Transaction::new_signed_with_payer(
            &[
                Instruction {
                    program_id: compute_budget::id(),
                    accounts: vec![],
                    data: vec![2, 0x40, 0x42, 0x0f, 0x00], // set unit limit 1000000
                },
                intent,
            ],
            Some(&payer.pubkey()),
            &[&payer],
            Hash::new_unique(),
        )
    }

    fn pump_instruction(mint: Pubkey, pool: Pubkey, wallet: Pubkey, data: Vec<u8>) -> Instruction {
        Instruction {
            program_id: Pubkey::from_str(PUMP_FUN_LEGACY_PROGRAM_ID).unwrap(),
            accounts: vec![
                AccountMeta::new_readonly(key(1), false),
                AccountMeta::new(key(2), false),
                AccountMeta::new_readonly(mint, false),
                AccountMeta::new(pool, false),
                AccountMeta::new(key(5), false),
                AccountMeta::new(key(6), false),
                AccountMeta::new(wallet, false),
                AccountMeta::new_readonly(key(8), false),
                AccountMeta::new_readonly(key(9), false),
                AccountMeta::new(key(10), false),
                AccountMeta::new_readonly(key(11), false),
                AccountMeta::new_readonly(key(12), false),
                AccountMeta::new_readonly(key(13), false),
                AccountMeta::new_readonly(key(14), false),
            ],
            data,
        }
    }

    fn decoder() -> TargetDecoder {
        TargetDecoder::new(
            AltCache::shared(),
            "http://localhost:8899",
            Duration::from_millis(50),
        )
    }

    #[test]
    fn a_pump_buy_decodes_mint_side_and_size() {
        let mint = Pubkey::new_unique();
        let pool = Pubkey::new_unique();
        let payer = Keypair::new();
        let mut data = PUMP_BUY_EXACT_SOL_IN.to_vec();
        data.extend_from_slice(&1_000_000u64.to_le_bytes());
        data.extend_from_slice(&42u64.to_le_bytes());
        let transaction = build(pump_instruction(mint, pool, payer.pubkey(), data));
        let signal = signal_for(&transaction);

        let outcome = futures_executor_block_on(decoder().decode(&signal, &[]));
        let DecodeOutcome::Intent(intent) = outcome else {
            panic!("expected an intent, got {outcome:?}");
        };
        assert_eq!(intent.dex, DexKind::PumpFunLegacy);
        assert_eq!(intent.side, Side::Buy);
        assert_eq!(intent.mint, Some(mint));
        assert_eq!(intent.pool, Some(pool));
        assert_eq!(intent.sol_amount, Some(1_000_000));
        assert_eq!(intent.token_amount, Some(42));
        assert_eq!(intent.wallet, payer.pubkey());
    }

    #[test]
    fn a_pump_sell_decodes_the_token_amount() {
        let mint = Pubkey::new_unique();
        let payer = Keypair::new();
        let mut data = PUMP_SELL.to_vec();
        data.extend_from_slice(&500u64.to_le_bytes());
        data.extend_from_slice(&1u64.to_le_bytes());
        let transaction = build(pump_instruction(
            mint,
            Pubkey::new_unique(),
            payer.pubkey(),
            data,
        ));
        let signal = signal_for(&transaction);

        let dec = decoder();
        let outcome = futures_executor_block_on(dec.decode(&signal, &[]));
        let DecodeOutcome::Intent(intent) = outcome else {
            panic!("expected an intent, got {outcome:?}");
        };
        assert_eq!(intent.side, Side::Sell);
        assert_eq!(intent.token_amount, Some(500));
        assert_eq!(intent.mint, Some(mint));
    }

    #[test]
    fn a_pump_swap_buy_decodes_against_the_base_mint() {
        let pool = Pubkey::new_unique();
        let base = Pubkey::new_unique();
        let quote = Pubkey::from_str(SOL_MINT).unwrap();
        let payer = Keypair::new();
        let mut data = PUMP_AMM_BUY_EXACT_QUOTE_IN.to_vec();
        data.extend_from_slice(&2_000_000u64.to_le_bytes());
        data.extend_from_slice(&7u64.to_le_bytes());
        data.push(0);
        let instruction = Instruction {
            program_id: Pubkey::from_str(PUMP_FUN_AMM_PROGRAM_ID).unwrap(),
            accounts: vec![
                AccountMeta::new(pool, false),
                AccountMeta::new(payer.pubkey(), false),
                AccountMeta::new_readonly(key(3), false),
                AccountMeta::new_readonly(base, false),
                AccountMeta::new_readonly(quote, false),
                AccountMeta::new(key(6), false),
                AccountMeta::new(key(7), false),
            ],
            data,
        };
        let signal = signal_for(&build(instruction));

        let outcome = futures_executor_block_on(decoder().decode(&signal, &[]));
        let DecodeOutcome::Intent(intent) = outcome else {
            panic!("expected an intent, got {outcome:?}");
        };
        assert_eq!(intent.dex, DexKind::PumpSwapAmm);
        assert_eq!(intent.side, Side::Buy);
        assert_eq!(intent.mint, Some(base));
        assert_eq!(intent.pool, Some(pool));
        assert_eq!(intent.sol_amount, Some(2_000_000));
    }

    #[test]
    fn a_raydium_swap_decodes_the_direction_from_the_wsol_leg() {
        let payer = Keypair::new();
        let token_program = spl_token::id();
        let wsol = Pubkey::from_str(SOL_MINT).unwrap();
        let source =
            get_associated_token_address_with_program_id(&payer.pubkey(), &wsol, &token_program);
        let mut data = vec![RAYDIUM_SWAP_BASE_IN];
        data.extend_from_slice(&3_000_000u64.to_le_bytes());
        data.extend_from_slice(&1u64.to_le_bytes());
        let mut accounts: Vec<AccountMeta> = (0..18)
            .map(|_| AccountMeta::new_readonly(key(20), false))
            .collect();
        accounts[0] = AccountMeta::new_readonly(token_program, false);
        accounts[1] = AccountMeta::new(Pubkey::new_unique(), false);
        accounts[15] = AccountMeta::new(source, false);
        accounts[16] = AccountMeta::new(key(21), false);
        accounts[17] = AccountMeta::new_readonly(payer.pubkey(), false);
        let instruction = Instruction {
            program_id: Pubkey::from_str(RAYDIUM_LEGACY_AMM_PROGRAM_ID).unwrap(),
            accounts,
            data,
        };
        let signal = signal_for(&build(instruction));

        let outcome = futures_executor_block_on(decoder().decode(&signal, &[]));
        let DecodeOutcome::Intent(intent) = outcome else {
            panic!("expected an intent, got {outcome:?}");
        };
        assert_eq!(intent.dex, DexKind::RaydiumAmmV4);
        assert_eq!(intent.side, Side::Buy, "spending wSOL is a buy");
        assert_eq!(intent.sol_amount, Some(3_000_000));
        assert_eq!(intent.mint, None, "the pool has to resolve the mint");
    }

    #[test]
    fn a_meteora_dbc_swap_decodes_mint_and_side() {
        let payer = Keypair::new();
        let base = Pubkey::new_unique();
        let wsol = Pubkey::from_str(SOL_MINT).unwrap();
        let token_program = spl_token::id();
        let input =
            get_associated_token_address_with_program_id(&payer.pubkey(), &wsol, &token_program);
        let mut data = ANCHOR_SWAP.to_vec();
        data.extend_from_slice(&900_000u64.to_le_bytes());
        data.extend_from_slice(&1u64.to_le_bytes());
        let instruction = Instruction {
            program_id: Pubkey::from_str(METEORA_DBC_PROGRAM_ID).unwrap(),
            accounts: vec![
                AccountMeta::new_readonly(key(1), false),
                AccountMeta::new_readonly(key(2), false),
                AccountMeta::new(key(3), false),
                AccountMeta::new(input, false),
                AccountMeta::new(key(4), false),
                AccountMeta::new(key(5), false),
                AccountMeta::new(key(6), false),
                AccountMeta::new_readonly(base, false),
                AccountMeta::new_readonly(wsol, false),
                AccountMeta::new_readonly(payer.pubkey(), false),
                AccountMeta::new_readonly(token_program, false),
                AccountMeta::new_readonly(token_program, false),
            ],
            data,
        };
        let signal = signal_for(&build(instruction));

        let outcome = futures_executor_block_on(decoder().decode(&signal, &[]));
        let DecodeOutcome::Intent(intent) = outcome else {
            panic!("expected an intent, got {outcome:?}");
        };
        assert_eq!(intent.dex, DexKind::MeteoraDbc);
        assert_eq!(intent.side, Side::Buy);
        assert_eq!(intent.mint, Some(base));
        assert_eq!(intent.sol_amount, Some(900_000));
    }

    fn balance(mint: Pubkey, owner: Pubkey, amount: u64) -> super::super::stream::TokenBalance {
        super::super::stream::TokenBalance {
            mint: mint.to_string(),
            owner: Some(owner.to_string()),
            amount,
        }
    }

    /// A transaction that only moves tokens is not a swap. Its wire names no
    /// programme but the companions every platform puts around one, so the
    /// balance change in `meta` is a transfer — never a sell of the token this
    /// copy holds, and never a buy.
    #[test]
    fn a_plain_token_transfer_is_not_read_as_a_swap() {
        let payer = Keypair::new();
        let wallet = payer.pubkey();
        let mint = Pubkey::new_unique();
        let transfer = Instruction {
            program_id: spl_token::id(),
            accounts: vec![
                AccountMeta::new(key(1), false),
                AccountMeta::new(key(2), false),
                AccountMeta::new_readonly(wallet, true),
            ],
            data: vec![3, 0, 0, 0, 0, 0, 0, 0, 0],
        };
        let transaction = Transaction::new_signed_with_payer(
            &[
                Instruction {
                    program_id: compute_budget::id(),
                    accounts: vec![],
                    data: vec![2, 0x40, 0x42, 0x0f, 0x00],
                },
                transfer,
            ],
            Some(&wallet),
            &[&payer],
            Hash::new_unique(),
        );
        let mut signal = signal_for(&transaction);
        signal.source = SignalSource::LaserStream;
        signal.meta = Some(TxMeta {
            err: None,
            pre_token_balances: vec![balance(mint, wallet, 5_000)],
            post_token_balances: vec![balance(mint, wallet, 1_000)],
        });

        let outcome = futures_executor_block_on(decoder().decode(&signal, &[wallet]));
        assert!(
            matches!(outcome, DecodeOutcome::Undecodable(_)),
            "a transfer is not a swap, got {outcome:?}"
        );
    }

    /// Several owners' balances move in a router swap. The watched wallet's
    /// own change is the trade to copy: a pool listed ahead of it must not
    /// take the intent, or the copy is looked up for a wallet no task follows.
    #[test]
    fn the_watched_wallet_is_tried_before_another_owner_in_meta() {
        let pool_owner = Pubkey::new_unique();
        let wallet = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let router_call = Instruction {
            program_id: key(99),
            accounts: vec![
                AccountMeta::new(pool_owner, false),
                AccountMeta::new(wallet, false),
            ],
            data: vec![1, 2, 3],
        };
        let mut signal = signal_for(&build(router_call));
        signal.source = SignalSource::LaserStream;
        signal.meta = Some(TxMeta {
            err: None,
            pre_token_balances: vec![balance(mint, pool_owner, 900_000), balance(mint, wallet, 100)],
            post_token_balances: vec![balance(mint, pool_owner, 800_000), balance(mint, wallet, 5_100)],
        });

        let outcome = futures_executor_block_on(decoder().decode(&signal, &[wallet]));
        let DecodeOutcome::Intent(intent) = outcome else {
            panic!("expected an intent, got {outcome:?}");
        };
        assert_eq!(
            intent.wallet, wallet,
            "the copy belongs to the watched wallet"
        );
        assert_eq!(intent.side, Side::Buy);
    }

    /// A PumpSwap pool quoted in another token is not this path's trade: the
    /// amount in its instruction is not lamports, so neither a buy nor a sell
    /// of it may be built natively.
    #[test]
    fn a_pump_swap_trade_against_another_quote_is_not_copied() {
        let payer = Keypair::new();
        let mut data = PUMP_AMM_BUY_EXACT_QUOTE_IN.to_vec();
        data.extend_from_slice(&2_000_000u64.to_le_bytes());
        data.extend_from_slice(&7u64.to_le_bytes());
        let instruction = Instruction {
            program_id: Pubkey::from_str(PUMP_FUN_AMM_PROGRAM_ID).unwrap(),
            accounts: vec![
                AccountMeta::new(Pubkey::new_unique(), false),
                AccountMeta::new(payer.pubkey(), false),
                AccountMeta::new_readonly(key(3), false),
                AccountMeta::new_readonly(Pubkey::new_unique(), false),
                AccountMeta::new_readonly(Pubkey::new_unique(), false),
                AccountMeta::new(key(6), false),
                AccountMeta::new(key(7), false),
            ],
            data,
        };
        let signal = signal_for(&build(instruction));

        let outcome = futures_executor_block_on(decoder().decode(&signal, &[]));
        assert!(
            matches!(outcome, DecodeOutcome::Undecodable(_)),
            "a pool quoted in another token is not copied, got {outcome:?}"
        );
    }

    /// The Axiom layout is route-dependent, so the account in front of wrapped
    /// SOL is the mint only when it is a token. A programme there means a
    /// layout this decoder has not seen, and guessing would send the copy's
    /// SOL into another token.
    #[test]
    fn an_axiom_buy_whose_mint_candidate_is_a_programme_is_not_copied() {
        let payer = Keypair::new();
        let transaction = axiom_buy_transaction(&payer, spl_token::id(), None);
        let signal = signal_for(&transaction);

        let outcome = futures_executor_block_on(decoder().decode(&signal, &[]));
        assert!(
            matches!(outcome, DecodeOutcome::Undecodable(_)),
            "a programme is never the token that was bought, got {outcome:?}"
        );
    }

    #[test]
    fn a_router_swap_is_recovered_from_meta() {
        let wallet = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let meta = TxMeta {
            err: None,
            pre_token_balances: vec![super::super::stream::TokenBalance {
                mint: mint.to_string(),
                owner: Some(wallet.to_string()),
                amount: 100,
            }],
            post_token_balances: vec![super::super::stream::TokenBalance {
                mint: mint.to_string(),
                owner: Some(wallet.to_string()),
                amount: 5_100,
            }],
        };
        let signal = CopySignal {
            source: SignalSource::LaserStream,
            slot: Some(9),
            tx_index: None,
            signature: [7; SIGNATURE_LEN],
            wire: Vec::new(),
            received_at: std::time::Instant::now(),
            status: None,
            meta: Some(meta),
        };

        let intent = intent_from_meta(&signal, &wallet).expect("the balance delta is a buy");
        assert_eq!(intent.side, Side::Buy);
        assert_eq!(intent.mint, Some(mint));
        assert_eq!(intent.token_amount, Some(5_000));
        assert!(intent.via_meta);
        assert_eq!(intent.dex, DexKind::Router);
    }

    #[test]
    fn a_failed_target_does_not_produce_an_intent() {
        let wallet = Pubkey::new_unique();
        let signal = CopySignal {
            source: SignalSource::LaserStream,
            slot: None,
            tx_index: None,
            signature: [8; SIGNATURE_LEN],
            wire: Vec::new(),
            received_at: std::time::Instant::now(),
            status: None,
            meta: Some(TxMeta {
                err: Some("InstructionError".to_owned()),
                ..TxMeta::default()
            }),
        };
        assert!(intent_from_meta(&signal, &wallet).is_none());
    }

    #[test]
    fn a_versioned_message_with_a_cached_lookup_table_resolves_without_rpc() {
        let payer = Keypair::new();
        let mint = Pubkey::new_unique();
        let pool = Pubkey::new_unique();
        let table_key = Pubkey::new_unique();

        let program = Pubkey::from_str(PUMP_FUN_LEGACY_PROGRAM_ID).unwrap();
        let mut static_keys = vec![payer.pubkey()];
        static_keys.extend((0..5).map(key));
        static_keys.push(program);
        // The mint, the pool and the account after them live in the lookup table;
        // the decoder has to expand the indexes before it can read the layout.
        let lookup_addresses = vec![mint, pool, key(30), key(31)];

        let mut data = PUMP_BUY_EXACT_SOL_IN.to_vec();
        data.extend_from_slice(&10u64.to_le_bytes());
        data.extend_from_slice(&1u64.to_le_bytes());

        let header = MessageHeader {
            num_required_signatures: 1,
            num_readonly_signed_accounts: 0,
            num_readonly_unsigned_accounts: 6,
        };
        // Static keys: [0] payer, [1..6] fillers, [7] program. Loaded keys start
        // at 8, so [8] mint, [9] pool and [10] the associated bonding curve.
        let program_id_index = 6u8;
        let message = crate::chains::solana::solana_sdk::message::v0::Message {
            header,
            account_keys: static_keys.clone(),
            recent_blockhash: Hash::new_unique(),
            instructions: vec![CompiledInstruction {
                program_id_index,
                accounts: vec![1, 2, 7, 8, 9, 5, 0],
                data,
            }],
            address_table_lookups: vec![MessageAddressTableLookup {
                account_key: table_key,
                writable_indexes: vec![0, 1],
                readonly_indexes: vec![2, 3],
            }],
        };
        let transaction = crate::chains::solana::solana_sdk::transaction::VersionedTransaction {
            signatures: vec![crate::chains::solana::solana_sdk::signature::Signature::default()],
            message: VersionedMessage::V0(message),
        };
        let wire = bincode::serialize(&transaction).unwrap();

        let cache = AltCache::shared();
        cache.insert(AddressLookupTableAccount {
            key: table_key,
            addresses: lookup_addresses.clone(),
        });

        let decoder = TargetDecoder::new(cache, "http://localhost:8899", Duration::from_millis(10));
        let signal = CopySignal {
            source: SignalSource::PreconfHelius,
            slot: Some(1),
            tx_index: Some(0),
            signature: [1; SIGNATURE_LEN],
            wire,
            received_at: std::time::Instant::now(),
            status: None,
            meta: None,
        };

        let outcome = futures_executor_block_on(decoder.decode(&signal, &[]));
        let DecodeOutcome::Intent(intent) = outcome else {
            panic!("expected an intent, got {outcome:?}");
        };
        assert_eq!(intent.dex, DexKind::PumpFunLegacy);
        assert_eq!(intent.side, Side::Buy);
        assert_eq!(intent.mint, Some(mint));
        assert_eq!(intent.pool, Some(pool));
    }

    /// The 29 accounts the `degen_lotus` Axiom swap carried: [0] the wallet,
    /// [5] and [21] pump.fun's programme, [6] the mint, [7] wrapped SOL — and
    /// at [10] the token's bonding curve when the token still trades on it.
    fn axiom_swap_accounts(
        wallet: Pubkey,
        mint: Pubkey,
        curve: Option<Pubkey>,
    ) -> Vec<AccountMeta> {
        let wsol = Pubkey::from_str(SOL_MINT).expect("wrapped SOL");
        let pump = Pubkey::from_str(PUMP_FUN_LEGACY_PROGRAM_ID).expect("pump.fun");
        let mut accounts: Vec<AccountMeta> = (0..29)
            .map(|index| {
                AccountMeta::new(
                    Pubkey::new_from_array([u8::try_from(index + 1).expect("29 accounts"); 32]),
                    false,
                )
            })
            .collect();
        // The roles the target transaction carried.
        accounts[0] = AccountMeta::new(wallet, true);
        accounts[1] = AccountMeta::new(wallet, false);
        accounts[3] = AccountMeta::new_readonly(system_program::id(), false);
        accounts[5] = AccountMeta::new_readonly(pump, false);
        accounts[6] = AccountMeta::new_readonly(mint, false);
        accounts[7] = AccountMeta::new_readonly(wsol, false);
        accounts[8] = AccountMeta::new_readonly(spl_token_2022::id(), false);
        accounts[9] = AccountMeta::new_readonly(spl_token::id(), false);
        if let Some(curve) = curve {
            accounts[10] = AccountMeta::new(curve, false);
        }
        accounts[13] = AccountMeta::new(wallet, false);
        accounts[19] = AccountMeta::new_readonly(system_program::id(), false);
        accounts[21] = AccountMeta::new_readonly(pump, false);
        accounts
    }

    /// The `degen_lotus` buy of 2026-12-06 12:33:08: Axiom's router
    /// programme, a first one-byte instruction, then the 29-account swap whose
    /// data leads with tag `0x00`, the SOL amount in and the token minimum out.
    fn axiom_buy_transaction(
        payer: &Keypair,
        mint: Pubkey,
        curve: Option<Pubkey>,
    ) -> Transaction {
        let wallet = payer.pubkey();
        let axiom = Pubkey::from_str(AXIOM_ROUTER_PROGRAM_ID).expect("Axiom's router");
        let accounts = axiom_swap_accounts(wallet, mint, curve);

        // tag 0x00, 1.824248708 SOL in, 47193876282605 base units minimum out.
        let mut data = vec![0x00];
        data.extend_from_slice(&1_824_248_708u64.to_le_bytes());
        data.extend_from_slice(&47_193_876_282_605u64.to_le_bytes());
        data.extend_from_slice(&[0x00, 0x01, 0x34, 0x82, 0x3c]);

        let setup = Instruction {
            program_id: axiom,
            accounts: accounts[..7].to_vec(),
            data: vec![0x05],
        };
        let swap = Instruction {
            program_id: axiom,
            accounts,
            data,
        };
        let fee = system_instruction::transfer(&wallet, &key(60), 1);
        Transaction::new_signed_with_payer(
            &[setup, swap, fee],
            Some(&wallet),
            &[payer],
            Hash::new_unique(),
        )
    }

    /// The exact instruction structure of the `degen_lotus` buy of
    /// 2026-12-06 12:33:08. The token still trades on pump.fun's bonding
    /// curve — the address derived from the mint is among the accounts — so
    /// the intent names that curve as the pool and the copy is built natively,
    /// without a quote.
    #[test]
    fn an_axiom_router_buy_decodes_wallet_mint_and_size() {
        let payer = Keypair::new();
        let wallet = payer.pubkey();
        let mint = Pubkey::new_unique();
        let curve =
            crate::chains::solana::swaps::direct::venues::pumpfun_legacy::bonding_curve_address(
                &mint,
            );
        let transaction = axiom_buy_transaction(&payer, mint, Some(curve));
        let signal = signal_for(&transaction);

        let outcome = futures_executor_block_on(decoder().decode(&signal, &[]));
        let DecodeOutcome::Intent(intent) = outcome else {
            panic!("expected an intent, got {outcome:?}");
        };
        assert_eq!(intent.dex, DexKind::PumpFunLegacy);
        assert_eq!(intent.side, Side::Buy);
        assert_eq!(intent.wallet, wallet);
        assert_eq!(intent.mint, Some(mint));
        assert_eq!(
            intent.pool,
            Some(curve),
            "the derived bonding curve is the pool to mirror"
        );
        assert_eq!(intent.sol_amount, Some(1_824_248_708));
        assert_eq!(intent.token_amount, Some(47_193_876_282_605));
        assert!(!intent.via_meta, "the size comes from the instruction");
    }

    /// The same buy after the token migrated: the derived bonding curve is not
    /// among the accounts, so the decoder names no pool and the copy stays on
    /// the router fallback instead of guessing a venue.
    #[test]
    fn an_axiom_router_buy_without_the_curve_names_no_pool() {
        let payer = Keypair::new();
        let mint = Pubkey::new_unique();
        let transaction = axiom_buy_transaction(&payer, mint, None);
        let signal = signal_for(&transaction);

        let outcome = futures_executor_block_on(decoder().decode(&signal, &[]));
        let DecodeOutcome::Intent(intent) = outcome else {
            panic!("expected an intent, got {outcome:?}");
        };
        assert_eq!(intent.dex, DexKind::Axiom);
        assert_eq!(intent.mint, Some(mint));
        assert_eq!(intent.pool, None, "the router names no pool to mirror");
        assert_eq!(intent.sol_amount, Some(1_824_248_708));
        assert_eq!(intent.token_amount, Some(47_193_876_282_605));
    }

    /// The routed Axiom layout the live target used on 2026-12-07: 66 accounts
    /// with an Axiom PDA at [0], the trader at [1], wrapped SOL at `wsol_at`
    /// and pump.fun's programme at `pump_at`, followed by its global account,
    /// the pool's mint and a quote mint that is not wrapped SOL. A buy lists
    /// the pump hop after the wSOL side (39, 13), a sell before it (5, 53).
    fn axiom_routed_transaction(
        payer: &Keypair,
        mint: Pubkey,
        quote: Pubkey,
        token_minimum: u64,
        pump_at: usize,
        wsol_at: usize,
    ) -> Transaction {
        let wallet = payer.pubkey();
        let axiom = Pubkey::from_str(AXIOM_ROUTER_PROGRAM_ID).expect("Axiom's router");
        let wsol = Pubkey::from_str(SOL_MINT).expect("wrapped SOL");
        let pump = Pubkey::from_str(PUMP_FUN_LEGACY_PROGRAM_ID).expect("pump.fun");
        let global = Pubkey::find_program_address(&[b"global"], &pump).0;
        let mut accounts: Vec<AccountMeta> = (0..66)
            .map(|index| {
                AccountMeta::new(
                    Pubkey::new_from_array([u8::try_from(index + 1).expect("66 accounts"); 32]),
                    false,
                )
            })
            .collect();
        accounts[0] = AccountMeta::new(key(70), false);
        accounts[1] = AccountMeta::new(wallet, true);
        accounts[wsol_at] = AccountMeta::new_readonly(wsol, false);
        accounts[pump_at] = AccountMeta::new_readonly(pump, false);
        accounts[pump_at + 1] = AccountMeta::new_readonly(global, false);
        accounts[pump_at + 2] = AccountMeta::new_readonly(mint, false);
        accounts[pump_at + 3] = AccountMeta::new_readonly(quote, false);

        // tag 0x00, 3.96 SOL in, the token minimum out.
        let mut data = vec![0x00];
        data.extend_from_slice(&3_960_000_000u64.to_le_bytes());
        data.extend_from_slice(&token_minimum.to_le_bytes());
        data.extend_from_slice(&[0x00, 0x01, 0x34, 0x82, 0x3c]);

        let swap = Instruction {
            program_id: axiom,
            accounts,
            data,
        };
        Transaction::new_signed_with_payer(&[swap], Some(&wallet), &[payer], Hash::new_unique())
    }

    /// A routed buy into a pump.fun pool quoted in another token. The trader
    /// signs the transaction but the route lists an Axiom PDA at [0], so the
    /// wallet is the signer wherever the route names it; the mint is the pool's
    /// own, not the account in front of wrapped SOL; and a pool that is not
    /// quoted in SOL names no native pool, even though the token's bonding
    /// curve is among the accounts.
    #[test]
    fn a_routed_axiom_buy_decodes_the_signer_and_the_pools_mint() {
        let payer = Keypair::new();
        let wallet = payer.pubkey();
        let mint = Pubkey::new_unique();
        let quote = Pubkey::new_unique();
        let transaction = axiom_routed_transaction(&payer, mint, quote, 36_255_981_921_225, 39, 13);
        let signal = signal_for(&transaction);

        let outcome = futures_executor_block_on(decoder().decode(&signal, &[]));
        let DecodeOutcome::Intent(intent) = outcome else {
            panic!("expected an intent, got {outcome:?}");
        };
        assert_eq!(intent.dex, DexKind::Axiom);
        assert_eq!(intent.side, Side::Buy);
        assert_eq!(intent.wallet, wallet);
        assert_eq!(intent.mint, Some(mint));
        assert_eq!(
            intent.pool, None,
            "a pool quoted in another token is left to the router"
        );
        assert_eq!(intent.sol_amount, Some(3_960_000_000));
        assert_eq!(intent.token_amount, Some(36_255_981_921_225));
    }

    /// The same route without a token minimum. A routed sell carries the token
    /// amount in the first field and zero in the second; it must never be read
    /// as a buy, whatever the account order says.
    #[test]
    fn a_routed_axiom_swap_without_a_token_minimum_is_not_copied() {
        let payer = Keypair::new();
        let transaction = axiom_routed_transaction(
            &payer,
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            0,
            39,
            13,
        );
        let signal = signal_for(&transaction);

        let outcome = futures_executor_block_on(decoder().decode(&signal, &[]));
        assert!(
            matches!(outcome, DecodeOutcome::Undecodable(_)),
            "a routed swap without a token minimum is no buy"
        );
    }

    /// A routed sell lists the pump hop before the wSOL side. The layout is not
    /// read at all, so the sell cannot become a buy.
    #[test]
    fn a_routed_axiom_sell_is_not_copied() {
        let payer = Keypair::new();
        let transaction =
            axiom_routed_transaction(&payer, Pubkey::new_unique(), Pubkey::new_unique(), 0, 5, 53);
        let signal = signal_for(&transaction);

        let outcome = futures_executor_block_on(decoder().decode(&signal, &[]));
        assert!(
            matches!(outcome, DecodeOutcome::Undecodable(_)),
            "a routed sell is not copied"
        );
    }

    /// The real routed buy of 2026-12-07 00:15:59 UTC (slot 478_380_559): a
    /// Solana transaction v1 whose Axiom route buys a pump.fun token quoted in
    /// another token. The trader signs at index 1 of the swap while an Axiom
    /// PDA sits at index 0, so the intent has to name the signer, the pool's
    /// own mint and no pool.
    #[tokio::test]
    async fn a_real_routed_axiom_buy_decodes_the_signer_and_the_pools_mint() {
        let wire = include_bytes!("../../tests/fixtures/helius/axiom-routed-v1-buy.bin").to_vec();
        let mint = Pubkey::from_str(
            include_str!("../../tests/fixtures/helius/axiom-routed-v1-buy-mint.txt").trim(),
        )
        .expect("the fixture names a mint");
        let signer = crate::helius::frame::decode_wire(&wire)
            .expect("the v1 wire decodes")
            .message
            .static_account_keys()
            .first()
            .copied()
            .expect("a transaction has a fee payer");
        let signal = CopySignal {
            source: SignalSource::Preprocessed,
            slot: Some(478_380_559),
            tx_index: None,
            signature: [0; SIGNATURE_LEN],
            wire,
            received_at: std::time::Instant::now(),
            status: None,
            meta: None,
        };

        let decoder = TargetDecoder::new(
            AltCache::shared(),
            "http://127.0.0.1:1".to_owned(),
            std::time::Duration::from_millis(50),
        );

        match decoder.decode(&signal, &[]).await {
            DecodeOutcome::Intent(intent) => {
                assert!(!intent.via_meta, "the wire itself has to carry the trade");
                assert!(intent.dex == DexKind::Axiom);
                assert!(intent.side == Side::Buy);
                assert!(
                    intent.wallet == signer,
                    "the signer, not the router's PDA at index 0"
                );
                assert!(
                    intent.mint == Some(mint),
                    "the pool's own mint, not the account in front of wrapped SOL"
                );
                assert!(intent.pool.is_none(), "the pool is quoted in another token");
                assert!(intent.sol_amount == Some(3_960_000_000));
                assert!(intent.token_amount == Some(36_255_981_921_225));
            }
            DecodeOutcome::Undecodable(reason) => {
                panic!("the real routed buy has to decode: {reason}")
            }
            DecodeOutcome::AltPending(reason) => {
                panic!("a v1 wire uses no lookup table: {reason}")
            }
        }
    }

    /// The real routed sell of 2026-12-07 00:16:04 UTC (slot 478_380_581): the
    /// same route in the other direction, pump.fun's pool first and wrapped SOL
    /// last. Nothing may be decoded from it.
    #[tokio::test]
    async fn a_real_routed_axiom_sell_is_not_decoded() {
        let wire = include_bytes!("../../tests/fixtures/helius/axiom-routed-v1-sell.bin").to_vec();
        let signal = CopySignal {
            source: SignalSource::Preprocessed,
            slot: Some(478_380_581),
            tx_index: None,
            signature: [0; SIGNATURE_LEN],
            wire,
            received_at: std::time::Instant::now(),
            status: None,
            meta: None,
        };

        let decoder = TargetDecoder::new(
            AltCache::shared(),
            "http://127.0.0.1:1".to_owned(),
            std::time::Duration::from_millis(50),
        );

        match decoder.decode(&signal, &[]).await {
            DecodeOutcome::Intent(_) => panic!("a routed sell must never decode into a copy"),
            DecodeOutcome::Undecodable(_) | DecodeOutcome::AltPending(_) => {}
        }
    }

    /// A real wire as the preprocessed stream delivers it: no status and no
    /// `meta`, so only the instructions can carry the trade.
    fn real_signal(wire: Vec<u8>) -> CopySignal {
        CopySignal {
            source: SignalSource::Preprocessed,
            slot: None,
            tx_index: None,
            signature: [0; SIGNATURE_LEN],
            wire,
            received_at: std::time::Instant::now(),
            status: None,
            meta: None,
        }
    }

    /// A decoder that cannot reach the network: a v1 wire names no lookup table.
    fn offline_decoder() -> TargetDecoder {
        TargetDecoder::new(
            AltCache::shared(),
            "http://127.0.0.1:1".to_owned(),
            Duration::from_millis(50),
        )
    }

    /// The fee payer of a wire, which is the trading wallet in every fixture.
    fn fee_payer(wire: &[u8]) -> Pubkey {
        frame::decode_wire(wire)
            .expect("the v1 wire decodes")
            .message
            .static_account_keys()
            .first()
            .copied()
            .expect("a transaction has a fee payer")
    }

    /// The accounts of the router's swap instruction in a real wire: the second
    /// top-level instruction, the one behind the router's own fee instruction.
    fn swap_accounts(wire: &[u8]) -> Vec<Pubkey> {
        let transaction = frame::decode_wire(wire).expect("the v1 wire decodes");
        let VersionedMessage::Legacy(message) = transaction.message else {
            panic!("a v1 wire is presented as a legacy message");
        };
        let swap = message.instructions.get(1).expect("the swap instruction");
        swap.accounts
            .iter()
            .map(|index| message.account_keys[*index as usize])
            .collect()
    }

    /// The real multi-hop buys of the DEV wallets (2026-12-08 17:35:55 UTC,
    /// 2026-12-09 00:31:03 UTC and 00:39:50 UTC): Solana transaction v1 wires
    /// whose Axiom route buys a pump.fun token through three or four hops, the
    /// first of which is quoted in wrapped SOL. The trader signs behind an
    /// Axiom account, and the router's second field is not the token amount.
    #[tokio::test]
    async fn a_real_multi_hop_axiom_buy_decodes_the_signer_and_the_route() {
        let wsol = Pubkey::from_str(SOL_MINT).expect("wrapped SOL");
        let cases: [(Vec<u8>, &str, u64, usize); 3] = [
            (
                include_bytes!("../../tests/fixtures/helius/axiom-multihop-v1-buy-1.bin").to_vec(),
                "3ZdYT3LCHPHSzJtoUp7pjbL55NSBchpqtqDZHJbXpump",
                4_973_829,
                3,
            ),
            (
                include_bytes!("../../tests/fixtures/helius/axiom-multihop-v1-buy-2.bin").to_vec(),
                "3KkuTuVAbYV8UF1X7dCN7vS6pLrdiFLQMzJrmA65pump",
                3_307_166,
                3,
            ),
            (
                include_bytes!("../../tests/fixtures/helius/axiom-multihop-v1-buy-3.bin").to_vec(),
                "7fMAaRnZorLyptDZsWMQkrxncVfZcwyiUEM9BiDDpump",
                799_128,
                4,
            ),
        ];
        for (wire, mint, sol_amount, hop_count) in cases {
            let signer = fee_payer(&wire);
            let mint = Pubkey::from_str(mint).expect("a mint");
            let signal = real_signal(wire.clone());

            match offline_decoder().decode(&signal, &[]).await {
                DecodeOutcome::Intent(intent) => {
                    assert!(!intent.via_meta, "the wire itself has to carry the trade");
                    assert_eq!(intent.dex, DexKind::Axiom);
                    assert_eq!(intent.side, Side::Buy);
                    assert_eq!(
                        intent.wallet, signer,
                        "the signer, not the router's account at index 0"
                    );
                    assert_eq!(
                        intent.mint,
                        Some(mint),
                        "the base mint of the last hop, not the account in front of wrapped SOL"
                    );
                    assert_eq!(intent.pool, None, "no single pool mirrors a chain");
                    assert_eq!(intent.sol_amount, Some(sol_amount));
                    assert!(
                        intent.token_amount.is_none(),
                        "the router's second field is not the token amount on a multi-hop route"
                    );

                    let route = intent
                        .route
                        .expect("the hop chain travels with the intent");
                    assert_eq!(route.hops.len(), hop_count);
                    assert_eq!(
                        route.hops[0].quote_mint, wsol,
                        "a buy starts in wrapped SOL"
                    );
                    assert_eq!(route.target(), mint);
                    assert_eq!(route.token_program, spl_token_2022::id());
                    assert_eq!(
                        route.buyback_recipient,
                        swap_accounts(&wire)[12],
                        "the account the target's own transaction named"
                    );
                    for pair in route.hops.windows(2) {
                        assert_eq!(
                            pair[0].base_mint, pair[1].quote_mint,
                            "each hop pays the next"
                        );
                    }
                }
                DecodeOutcome::Undecodable(reason) => {
                    panic!("the real multi-hop buy has to decode: {reason}")
                }
                DecodeOutcome::AltPending(reason) => {
                    panic!("a v1 wire uses no lookup table: {reason}")
                }
            }
        }
    }

    /// The real multi-hop sells of the DEV wallets (2026-12-08 and 2026-12-09):
    /// the same routes in the other direction, the curve hop first and wrapped
    /// SOL last, with no token minimum. Nothing may be decoded from them.
    #[tokio::test]
    async fn a_real_multi_hop_axiom_sell_is_not_decoded() {
        for wire in [
            include_bytes!("../../tests/fixtures/helius/axiom-multihop-v1-sell-1.bin").to_vec(),
            include_bytes!("../../tests/fixtures/helius/axiom-multihop-v1-sell-2.bin").to_vec(),
            include_bytes!("../../tests/fixtures/helius/axiom-multihop-v1-sell-3.bin").to_vec(),
        ] {
            let signal = real_signal(wire);

            match offline_decoder().decode(&signal, &[]).await {
                DecodeOutcome::Intent(_) => {
                    panic!("a multi-hop sell must never decode into a copy")
                }
                DecodeOutcome::Undecodable(_) | DecodeOutcome::AltPending(_) => {}
            }
        }
    }

    /// The arguments of `create_coin_and_buy_jupiter_bonding_curve`: the
    /// discriminator, three length-prefixed strings, the creator key, the SOL
    /// amount in, the token minimum out and seven option bytes.
    fn create_and_buy_data(creator: Pubkey, sol_amount: u64, token_minimum: u64) -> Vec<u8> {
        let mut data = vec![0x7e, 0x9c, 0xb6, 0x0d, 0xc8, 0xb5, 0xc5, 0x9e];
        for text in ["TEST", "TST", "https://example.invalid/meta.json"] {
            data.extend_from_slice(&(text.len() as u32).to_le_bytes());
            data.extend_from_slice(text.as_bytes());
        }
        data.extend_from_slice(creator.as_ref());
        data.extend_from_slice(&sol_amount.to_le_bytes());
        data.extend_from_slice(&token_minimum.to_le_bytes());
        data.extend_from_slice(&[0x00, 0x09, 0x03, 0x00, 0x00, 0x00, 0x00]);
        data
    }

    /// pump.fun's routing programme creating a coin and buying it in one
    /// instruction: the creator at [0], pump.fun's programme at [12] followed
    /// by its global account, the new mint at [19] with its quote mint and
    /// bonding curve at [20] and [21].
    fn pump_routing_create_and_buy_transaction(
        creator: &Keypair,
        mint: &Keypair,
        quote: Pubkey,
        data: Vec<u8>,
        mint_signs: bool,
    ) -> Transaction {
        let pump = Pubkey::from_str(PUMP_FUN_LEGACY_PROGRAM_ID).expect("pump.fun");
        let global = Pubkey::find_program_address(&[b"global"], &pump).0;
        let curve = pumpfun_legacy::bonding_curve_address(&mint.pubkey());
        let routing =
            Pubkey::from_str("6Vo3245eszAb5wuqEMw8mGdbfRUdKbHhDHP5LcaGuTAB").expect("routing");
        let mut accounts: Vec<AccountMeta> = (0..30)
            .map(|index| AccountMeta::new(key(100 + index), false))
            .collect();
        accounts[0] = AccountMeta::new(creator.pubkey(), true);
        accounts[12] = AccountMeta::new_readonly(pump, false);
        accounts[13] = AccountMeta::new_readonly(global, false);
        accounts[19] = AccountMeta::new(mint.pubkey(), mint_signs);
        accounts[20] = AccountMeta::new_readonly(quote, false);
        accounts[21] = AccountMeta::new(curve, false);

        let instruction = Instruction {
            program_id: routing,
            accounts,
            data,
        };
        let mut signers = vec![creator];
        if mint_signs {
            signers.push(mint);
        }
        Transaction::new_signed_with_payer(
            &[instruction],
            Some(&creator.pubkey()),
            &signers,
            Hash::new_unique(),
        )
    }

    /// A create-and-buy is a buy like any other: the creator pays the SOL and
    /// receives the new token. The mint is the one that signs its own creation.
    #[test]
    fn a_pump_routing_create_and_buy_decodes_the_created_mint() {
        let creator = Keypair::new();
        let mint = Keypair::new();
        let data = create_and_buy_data(creator.pubkey(), 49_775_000, 769_337_233_090_510);
        let transaction = pump_routing_create_and_buy_transaction(
            &creator,
            &mint,
            Pubkey::new_unique(),
            data,
            true,
        );
        let signal = signal_for(&transaction);

        let outcome = futures_executor_block_on(decoder().decode(&signal, &[]));
        let DecodeOutcome::Intent(intent) = outcome else {
            panic!("expected an intent, got {outcome:?}");
        };
        assert_eq!(intent.dex, DexKind::Router);
        assert_eq!(intent.side, Side::Buy);
        assert_eq!(intent.wallet, creator.pubkey());
        assert_eq!(intent.mint, Some(mint.pubkey()));
        assert_eq!(intent.pool, None, "the router names no pool to mirror");
        assert_eq!(intent.sol_amount, Some(49_775_000));
        assert_eq!(intent.token_amount, Some(769_337_233_090_510));
        assert!(!intent.via_meta, "the size comes from the instruction");
    }

    /// Only the mint of the coin being created signs the transaction. Without
    /// that signature the instruction creates nothing, so no token is named.
    #[test]
    fn a_pump_routing_create_and_buy_whose_mint_does_not_sign_is_not_copied() {
        let creator = Keypair::new();
        let mint = Keypair::new();
        let data = create_and_buy_data(creator.pubkey(), 49_775_000, 769_337_233_090_510);
        let transaction = pump_routing_create_and_buy_transaction(
            &creator,
            &mint,
            Pubkey::new_unique(),
            data,
            false,
        );
        let signal = signal_for(&transaction);

        let outcome = futures_executor_block_on(decoder().decode(&signal, &[]));
        assert!(
            matches!(outcome, DecodeOutcome::Undecodable(_)),
            "a mint that does not sign is not being created"
        );
    }

    /// The argument list has to end exactly where the layout says. A string
    /// length that runs past the data, or a single byte more than the seven
    /// option bytes, is not this instruction.
    #[test]
    fn a_pump_routing_create_and_buy_with_a_malformed_argument_list_is_not_copied() {
        let creator = Keypair::new();
        let mint = Keypair::new();
        let good = create_and_buy_data(creator.pubkey(), 49_775_000, 769_337_233_090_510);

        let mut overrun = good.clone();
        overrun[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut trailing = good.clone();
        trailing.push(0);
        let mut short = good.clone();
        short.truncate(good.len() - 1);

        for data in [overrun, trailing, short] {
            let transaction = pump_routing_create_and_buy_transaction(
                &creator,
                &mint,
                Pubkey::new_unique(),
                data,
                true,
            );
            let signal = signal_for(&transaction);

            let outcome = futures_executor_block_on(decoder().decode(&signal, &[]));
            assert!(
                matches!(outcome, DecodeOutcome::Undecodable(_)),
                "a malformed argument list is not a create-and-buy"
            );
        }
    }

    /// The creator named in the arguments is the wallet that pays. An
    /// instruction whose creator is somebody else is not the signer's trade.
    #[test]
    fn a_pump_routing_create_and_buy_named_for_another_creator_is_not_copied() {
        let creator = Keypair::new();
        let mint = Keypair::new();
        let data = create_and_buy_data(Pubkey::new_unique(), 49_775_000, 769_337_233_090_510);
        let transaction = pump_routing_create_and_buy_transaction(
            &creator,
            &mint,
            Pubkey::new_unique(),
            data,
            true,
        );
        let signal = signal_for(&transaction);

        let outcome = futures_executor_block_on(decoder().decode(&signal, &[]));
        assert!(
            matches!(outcome, DecodeOutcome::Undecodable(_)),
            "another creator's coin is not the signer's trade"
        );
    }

    /// The routing programme also sells. A sell carries the same accounts and
    /// the same argument shape under another discriminator, and must stay
    /// undecoded.
    #[test]
    fn a_pump_routing_instruction_that_is_not_a_create_and_buy_is_not_copied() {
        let creator = Keypair::new();
        let mint = Keypair::new();
        let mut data = create_and_buy_data(creator.pubkey(), 49_775_000, 769_337_233_090_510);
        data[..8].copy_from_slice(&[51, 230, 133, 164, 1, 127, 131, 173]);
        let transaction = pump_routing_create_and_buy_transaction(
            &creator,
            &mint,
            Pubkey::new_unique(),
            data,
            true,
        );
        let signal = signal_for(&transaction);

        let outcome = futures_executor_block_on(decoder().decode(&signal, &[]));
        assert!(
            matches!(outcome, DecodeOutcome::Undecodable(_)),
            "only a create-and-buy is decoded from the routing programme"
        );
    }

    /// The real create-and-buys of the DEV wallets (2026-12-08 and 2026-12-09):
    /// Solana transaction v1 wires in which pump.fun's routing programme creates
    /// a coin quoted in another pump.fun token and buys it in the same
    /// instruction. The creator signs at index 0 and the new mint at index 1;
    /// the token minimum is 98 % of what the creator received on chain.
    #[tokio::test]
    async fn a_real_pump_routing_create_and_buy_decodes_the_created_mint() {
        let cases: [(Vec<u8>, &str, u64, u64); 3] = [
            (
                include_bytes!("../../tests/fixtures/helius/pump-routing-create-buy-v1-1.bin")
                    .to_vec(),
                "9HBafwaAQo8ueuz45vi1oRQ4Cv6gvHrnqfih9uVJpump",
                49_775_000,
                769_337_233_090_510,
            ),
            (
                include_bytes!("../../tests/fixtures/helius/pump-routing-create-buy-v1-2.bin")
                    .to_vec(),
                "BPQXX8mp4xsKJbqdoKx5SrFPyEAsKdC6xwhJ7Rqpump",
                6_669_850,
                773_523_597_563_996,
            ),
            (
                include_bytes!("../../tests/fixtures/helius/pump-routing-create-buy-v1-3.bin")
                    .to_vec(),
                "7fMAaRnZorLyptDZsWMQkrxncVfZcwyiUEM9BiDDpump",
                129_415_000,
                773_676_314_452_029,
            ),
        ];
        for (wire, mint, sol_amount, token_minimum) in cases {
            let signer = fee_payer(&wire);
            let signal = real_signal(wire);

            match offline_decoder().decode(&signal, &[]).await {
                DecodeOutcome::Intent(intent) => {
                    assert!(!intent.via_meta, "the wire itself has to carry the trade");
                    assert!(intent.dex == DexKind::Router);
                    assert!(intent.side == Side::Buy);
                    assert!(intent.wallet == signer, "the creator pays for the coin");
                    assert!(
                        intent.mint == Pubkey::from_str(mint).ok(),
                        "the coin that signs its own creation"
                    );
                    assert!(intent.pool.is_none(), "the router names no pool to mirror");
                    assert!(intent.sol_amount == Some(sol_amount));
                    assert!(intent.token_amount == Some(token_minimum));
                }
                DecodeOutcome::Undecodable(reason) => {
                    panic!("the real create-and-buy has to decode: {reason}")
                }
                DecodeOutcome::AltPending(reason) => {
                    panic!("a v1 wire uses no lookup table: {reason}")
                }
            }
        }
    }

    #[test]
    fn an_unknown_venue_is_reported_not_guessed() {
        let payer = Keypair::new();
        let instruction = Instruction {
            program_id: Pubkey::new_unique(),
            accounts: vec![AccountMeta::new_readonly(payer.pubkey(), false)],
            data: vec![1, 2, 3],
        };
        let signal = signal_for(&build(instruction));
        let outcome = futures_executor_block_on(decoder().decode(&signal, &[]));
        assert!(matches!(outcome, DecodeOutcome::Undecodable(_)));
    }

    /// The instructions a trading platform wraps around a swap: the compute
    /// budget, its fee, the tips to the block engine and to the submission
    /// network, the token account and a MEV guard. None of them trades; every
    /// one has to be stepped over to reach the swap.
    fn platform_companions(payer: &Keypair, mint: &Pubkey) -> Vec<Instruction> {
        vec![
            ComputeBudgetInstruction::set_compute_unit_limit(1_400_000),
            ComputeBudgetInstruction::set_compute_unit_price(50_000),
            system_instruction::transfer(&payer.pubkey(), &key(40), 50_000),
            system_instruction::transfer(&payer.pubkey(), &key(41), 1_000_000),
            system_instruction::transfer(&payer.pubkey(), &key(42), 3_000_000),
            // The token account, created only when it is missing.
            spl_associated_token_account::instruction::create_associated_token_account_idempotent(
                &payer.pubkey(),
                &payer.pubkey(),
                mint,
                &spl_token::id(),
            ),
            Instruction {
                program_id: key(43),
                accounts: vec![AccountMeta::new_readonly(payer.pubkey(), true)],
                data: vec![1, 2, 3],
            },
        ]
    }

    /// The brief's case (c): a swap with everything a platform puts around it,
    /// before and after, is decoded from its instructions alone.
    #[test]
    fn a_platform_transaction_decodes_its_swap_despite_everything_around_it() {
        let mint = Pubkey::new_unique();
        let pool = Pubkey::new_unique();
        let payer = Keypair::new();
        let mut data = PUMP_BUY_EXACT_SOL_IN.to_vec();
        data.extend_from_slice(&800_000u64.to_le_bytes());
        data.extend_from_slice(&9_000u64.to_le_bytes());

        let mut instructions = platform_companions(&payer, &mint);
        instructions.push(pump_instruction(mint, pool, payer.pubkey(), data));
        instructions.extend(platform_companions(&payer, &mint));
        let transaction = Transaction::new_signed_with_payer(
            &instructions,
            Some(&payer.pubkey()),
            &[&payer],
            Hash::new_unique(),
        );
        let signal = signal_for(&transaction);

        let outcome = futures_executor_block_on(decoder().decode(&signal, &[]));
        let DecodeOutcome::Intent(intent) = outcome else {
            panic!("expected an intent, got {outcome:?}");
        };
        assert!(!intent.via_meta, "the swap is read from the instructions");
        assert_eq!(intent.dex, DexKind::PumpFunLegacy);
        assert_eq!(intent.side, Side::Buy);
        assert_eq!(intent.mint, Some(mint));
        assert_eq!(intent.pool, Some(pool));
        assert_eq!(intent.sol_amount, Some(800_000));
        assert_eq!(intent.token_amount, Some(9_000));
        assert_eq!(intent.wallet, payer.pubkey());
    }

    #[test]
    fn companion_programmes_are_recognised_and_venues_are_not() {
        for program in [
            compute_budget::id(),
            system_program::id(),
            spl_token::id(),
            spl_token_2022::id(),
            spl_associated_token_account::id(),
        ] {
            assert!(is_companion(&program), "{program} carries no swap");
        }
        for venue in [
            PUMP_FUN_LEGACY_PROGRAM_ID,
            PUMP_FUN_AMM_PROGRAM_ID,
            RAYDIUM_LEGACY_AMM_PROGRAM_ID,
        ] {
            let venue = Pubkey::from_str(venue).expect("a venue id");
            assert!(!is_companion(&venue), "{venue} is a venue");
        }
    }

    /// The bytes of a lookup table account holding `addresses`, as the chain
    /// stores it: the SDK's own 56-byte meta, then the raw addresses.
    fn lookup_table(addresses: &[Pubkey]) -> Vec<u8> {
        use crate::chains::solana::solana_sdk::address_lookup_table::state::LookupTableMeta;

        AddressLookupTable {
            meta: LookupTableMeta::default(),
            addresses: std::borrow::Cow::Owned(addresses.to_vec()),
        }
        .serialize_for_tests()
        .expect("a lookup table serialises")
    }

    /// A platform extends its lookup table after the cache read it. The
    /// message then names addresses the cached table does not have; the
    /// decoder reads the table again instead of giving up on the swap.
    #[tokio::test]
    async fn an_extended_lookup_table_is_read_again() {
        let payer = Keypair::new();
        let mint = Pubkey::new_unique();
        let pool = Pubkey::new_unique();
        let table_key = Pubkey::new_unique();
        let extended = vec![mint, pool, key(30), key(31)];

        let (url, asked) = rpc(move |method, _| {
            assert_eq!(method, "getAccountInfo");
            json!({
                "value": { "data": [base64::engine::general_purpose::STANDARD.encode(lookup_table(&extended)), "base64"] }
            })
        })
        .await;

        // What the cache holds: the table before its last extension.
        let cache = AltCache::new(8);
        cache.insert(AddressLookupTableAccount {
            key: table_key,
            addresses: vec![mint, pool],
        });

        // The layout of the cached-table test above: [8] the mint, [9] the
        // pool, [10] the bonding curve, which only the extended table holds.
        let program = Pubkey::from_str(PUMP_FUN_LEGACY_PROGRAM_ID).unwrap();
        let mut static_keys = vec![payer.pubkey()];
        static_keys.extend((0..5).map(key));
        static_keys.push(program);
        let mut data = PUMP_BUY_EXACT_SOL_IN.to_vec();
        data.extend_from_slice(&10u64.to_le_bytes());
        data.extend_from_slice(&1u64.to_le_bytes());
        let message = MessageV0 {
            header: MessageHeader {
                num_required_signatures: 1,
                num_readonly_signed_accounts: 0,
                num_readonly_unsigned_accounts: 6,
            },
            account_keys: static_keys,
            recent_blockhash: Hash::new_unique(),
            instructions: vec![CompiledInstruction {
                program_id_index: 6,
                accounts: vec![1, 2, 7, 8, 9, 10, 0],
                data,
            }],
            address_table_lookups: vec![MessageAddressTableLookup {
                account_key: table_key,
                writable_indexes: vec![0, 1],
                readonly_indexes: vec![2, 3],
            }],
        };
        let wire = bincode::serialize(&VersionedTransaction {
            signatures: vec![Signature::default()],
            message: VersionedMessage::V0(message),
        })
        .expect("a versioned transaction serialises");
        let signal = CopySignal {
            source: SignalSource::PreconfHelius,
            slot: Some(1),
            tx_index: Some(0),
            signature: [2; SIGNATURE_LEN],
            wire,
            received_at: std::time::Instant::now(),
            status: None,
            meta: None,
        };

        let decoder = TargetDecoder::new(cache.clone(), url, Duration::from_millis(500));
        let outcome = decoder.decode(&signal, &[]).await;
        let DecodeOutcome::Intent(intent) = outcome else {
            panic!("expected an intent, got {outcome:?}");
        };
        assert_eq!((intent.mint, intent.pool), (Some(mint), Some(pool)));
        assert_eq!(
            cache.get(&table_key).map(|table| table.addresses.len()),
            Some(4),
            "the cache keeps the extended table"
        );
        assert_eq!(
            asked.lock().expect("the asked requests").len(),
            1,
            "the table is read again exactly once"
        );
    }

    /// A minimal blocking executor for the tests: `tokio` is available, but the
    /// decoder tests do not need a runtime of their own beyond one thread.
    fn futures_executor_block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a current-thread runtime builds")
            .block_on(future)
    }

    #[test]
    fn the_lookup_table_program_id_is_the_alt_program() {
        assert_eq!(lookup_table_program_id(), alt_program::id());
    }

    #[test]
    fn an_empty_legacy_message_flattens_to_nothing() {
        // Guards the decoder's contract that `Message` is what `flatten` needs:
        // the legacy arm takes its keys straight off the message.
        let message = Message {
            header: MessageHeader::default(),
            account_keys: vec![],
            recent_blockhash: Hash::default(),
            instructions: vec![],
        };
        let flat =
            flatten(&VersionedMessage::Legacy(message), &[]).expect("empty messages flatten");
        assert!(flat.is_empty());
    }
    /// A v1 wire the parser rejects still leaves the reconciliation stream's
    /// `meta` to describe the trade.
    #[tokio::test]
    async fn a_version_one_wire_is_still_copied_through_meta() {
        let wallet = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let mut wire = vec![0x81u8];
        wire.extend_from_slice(&[0x00; 96]);

        let meta = TxMeta {
            err: None,
            pre_token_balances: vec![crate::helius::stream::TokenBalance {
                mint: mint.to_string(),
                owner: Some(wallet.to_string()),
                amount: 10,
            }],
            post_token_balances: vec![crate::helius::stream::TokenBalance {
                mint: mint.to_string(),
                owner: Some(wallet.to_string()),
                amount: 4_010,
            }],
        };
        let mut signal = CopySignal {
            source: SignalSource::LaserStream,
            slot: Some(11),
            tx_index: None,
            signature: [9; SIGNATURE_LEN],
            wire: wire.clone(),
            received_at: std::time::Instant::now(),
            status: None,
            meta: None,
        };

        let decoder = TargetDecoder::new(
            AltCache::shared(),
            "http://127.0.0.1:1".to_owned(),
            std::time::Duration::from_millis(50),
        );

        match decoder.decode(&signal, &[wallet]).await {
            DecodeOutcome::Undecodable(reason) => assert!(
                reason.to_lowercase().contains("v1"),
                "the reason names the format: {reason}"
            ),
            other => panic!("a v1 wire alone cannot be decoded: {other:?}"),
        }

        signal.meta = Some(meta);
        match decoder.decode(&signal, &[wallet]).await {
            DecodeOutcome::Intent(intent) => {
                assert!(intent.via_meta, "the meta path produced it");
                assert_eq!(intent.mint, Some(mint));
                assert_eq!(intent.side, Side::Buy);
            }
            other => panic!("meta has to rescue the trade: {other:?}"),
        }
    }

    /// The real `palletswastaken` buy at 13:46:09 UTC: a 944-byte Solana
    /// transaction v1. The locked SDK has no v1 model, so the decoder has to
    /// read it through the local v1 parser and take the exact same fast path a
    /// legacy transaction would: Axiom buy, SOL amount, pump.fun curve.
    #[tokio::test]
    async fn a_real_version_one_buy_decodes_into_a_native_pump_intent() {
        let wallet = Pubkey::from_str("6AhH7XGofKCU3NGrYNGA8DFmFdw7CtY34CzfTs3u99sm").unwrap();
        let mint = Pubkey::from_str("gRjCbmsyCK88trqq74cCHnezL7vue4av2BLc6FFVgCm").unwrap();
        let wire =
            include_bytes!("../../tests/fixtures/helius/palletswastaken-v1-buy.bin").to_vec();
        let signal = CopySignal {
            source: SignalSource::Preprocessed,
            slot: Some(478_186_701),
            tx_index: Some(4),
            signature: [0; SIGNATURE_LEN],
            wire,
            received_at: std::time::Instant::now(),
            status: None,
            meta: None,
        };

        let decoder = TargetDecoder::new(
            AltCache::shared(),
            "http://127.0.0.1:1".to_owned(),
            std::time::Duration::from_millis(50),
        );

        match decoder.decode(&signal, &[]).await {
            DecodeOutcome::Intent(intent) => {
                assert!(!intent.via_meta, "the wire itself has to carry the trade");
                assert_eq!(intent.dex, DexKind::PumpFunLegacy);
                assert_eq!(intent.side, Side::Buy);
                assert_eq!(intent.mint, Some(mint));
                assert_eq!(intent.wallet, wallet);
                assert_eq!(intent.sol_amount, Some(2_970_000_000));
                assert_eq!(intent.token_amount, Some(36_926_209_991_772));
                assert_eq!(
                    intent.pool,
                    Some(pumpfun_legacy::bonding_curve_address(&mint))
                );
            }
            other => panic!("the real v1 buy has to decode natively, got {other:?}"),
        }
    }

    /// The 17 accounts `buy_exact_quote_in_v3` names, in IDL order.
    fn pump_v3_instruction(
        mint: Pubkey,
        pool: Pubkey,
        wallet: Pubkey,
        data: Vec<u8>,
    ) -> Instruction {
        let quote = Pubkey::from_str(SOL_MINT).unwrap();
        Instruction {
            program_id: Pubkey::from_str(PUMP_FUN_LEGACY_PROGRAM_ID).unwrap(),
            accounts: vec![
                AccountMeta::new_readonly(key(1), false), // global
                AccountMeta::new_readonly(mint, false),   // base mint
                AccountMeta::new_readonly(quote, false),  // quote mint
                AccountMeta::new_readonly(key(3), false), // base token program
                AccountMeta::new_readonly(key(4), false), // quote token program
                AccountMeta::new(pool, false),            // bonding curve
                AccountMeta::new(key(6), false),          // associated base bonding curve
                AccountMeta::new(key(7), false),          // associated quote bonding curve
                AccountMeta::new(wallet, false),          // user
                AccountMeta::new(key(9), false),          // associated base user
                AccountMeta::new(key(10), false),         // associated quote user
                AccountMeta::new(key(11), false),         // user volume accumulator
                AccountMeta::new_readonly(key(12), false), // fee config
                AccountMeta::new_readonly(key(13), false), // buyback fee recipient
                AccountMeta::new_readonly(key(14), false), // system program
                AccountMeta::new_readonly(key(15), false), // event authority
                AccountMeta::new_readonly(key(16), false), // program
            ],
            data,
        }
    }

    fn v3_buy_data(spendable_quote_in: u64, min_tokens_out: u64) -> Vec<u8> {
        let mut data = PUMP_BUY_EXACT_QUOTE_IN_V3.to_vec();
        data.extend_from_slice(&spendable_quote_in.to_le_bytes());
        data.extend_from_slice(&min_tokens_out.to_le_bytes());
        data.push(0); // partial_fill: None
        data
    }

    fn signal_from(
        transaction: &Transaction,
        source: SignalSource,
        status: Option<PreconfStatus>,
        meta: Option<TxMeta>,
    ) -> CopySignal {
        let wire = bincode::serialize(transaction).expect("a signed transaction serialises");
        CopySignal {
            source,
            slot: Some(42),
            tx_index: Some(3),
            signature: transaction.signatures[0].as_ref().try_into().unwrap(),
            wire,
            received_at: std::time::Instant::now(),
            status,
            meta,
        }
    }

    /// `buy_exact_quote_in_v3` is only safe to copy when the delivery proves
    /// the transaction succeeded. A `preprocessed` frame carries no status, so
    /// the decoder must not claim it: the signature stays unclaimed and a
    /// later status-bearing delivery can still copy it.
    #[tokio::test]
    async fn a_v3_buy_without_a_success_status_is_left_unclaimed() {
        let mint = Pubkey::new_unique();
        let pool = Pubkey::new_unique();
        let wallet = Keypair::new().pubkey();
        let transaction = build(pump_v3_instruction(
            mint,
            pool,
            wallet,
            v3_buy_data(50_000_000, 1_000),
        ));
        let signal = signal_from(&transaction, SignalSource::Preprocessed, None, None);

        match decoder().decode(&signal, &[]).await {
            DecodeOutcome::Undecodable(reason) => assert!(
                reason.contains("status"),
                "the reason names the missing status: {reason}"
            ),
            other => panic!("a status-less v3 buy must not decode, got {other:?}"),
        }
    }

    /// A BAM preconfirmation (`status == 2`) is not a success proof either:
    /// the transaction may still fail, so the v3 buy stays unclaimed.
    #[tokio::test]
    async fn a_bam_preconfirmation_cannot_claim_a_v3_buy() {
        let mint = Pubkey::new_unique();
        let pool = Pubkey::new_unique();
        let wallet = Keypair::new().pubkey();
        let transaction = build(pump_v3_instruction(
            mint,
            pool,
            wallet,
            v3_buy_data(50_000_000, 1_000),
        ));
        let signal = signal_from(
            &transaction,
            SignalSource::PreconfBam,
            Some(PreconfStatus::BamPreconf),
            None,
        );

        match decoder().decode(&signal, &[]).await {
            DecodeOutcome::Undecodable(reason) => assert!(
                reason.contains("status"),
                "the reason names the missing status: {reason}"
            ),
            other => panic!("a BAM preconfirmation must not claim a v3 buy, got {other:?}"),
        }
    }

    /// A `preconf_helius` delivery with `status == 1` proves the leader
    /// executed the transaction successfully, so the v3 buy is safe to copy.
    #[tokio::test]
    async fn a_v3_buy_decodes_from_a_successful_preconfirmation() {
        let mint = Pubkey::new_unique();
        let pool = Pubkey::new_unique();
        let wallet = Keypair::new().pubkey();
        let transaction = build(pump_v3_instruction(
            mint,
            pool,
            wallet,
            v3_buy_data(50_000_000, 1_000),
        ));
        let signal = signal_from(
            &transaction,
            SignalSource::PreconfHelius,
            Some(PreconfStatus::HeliusSuccess),
            None,
        );

        let outcome = decoder().decode(&signal, &[]).await;
        let DecodeOutcome::Intent(intent) = outcome else {
            panic!("a successful preconfirmation has to decode, got {outcome:?}");
        };
        assert_eq!(intent.dex, DexKind::PumpFunLegacy);
        assert_eq!(intent.side, Side::Buy);
        assert_eq!(intent.mint, Some(mint));
        assert_eq!(intent.pool, Some(pool));
        assert_eq!(intent.wallet, wallet);
        assert_eq!(intent.sol_amount, Some(50_000_000));
        assert_eq!(intent.token_amount, Some(1_000));
    }

    /// LaserStream delivers the transaction's `meta`: a null `err` is the
    /// success proof, an error is not.
    #[tokio::test]
    async fn a_laserstream_v3_buy_needs_a_null_err() {
        let mint = Pubkey::new_unique();
        let pool = Pubkey::new_unique();
        let wallet = Keypair::new().pubkey();
        let transaction = build(pump_v3_instruction(
            mint,
            pool,
            wallet,
            v3_buy_data(50_000_000, 1_000),
        ));
        let success = signal_from(
            &transaction,
            SignalSource::LaserStream,
            None,
            Some(TxMeta {
                err: None,
                pre_token_balances: vec![],
                post_token_balances: vec![],
            }),
        );

        let outcome = decoder().decode(&success, &[]).await;
        let DecodeOutcome::Intent(intent) = outcome else {
            panic!("a null err has to prove the v3 buy, got {outcome:?}");
        };
        assert_eq!(intent.sol_amount, Some(50_000_000));
        assert_eq!(intent.token_amount, Some(1_000));

        let failed = signal_from(
            &transaction,
            SignalSource::LaserStream,
            None,
            Some(TxMeta {
                err: Some("InstructionError(0, Custom(1))".to_owned()),
                pre_token_balances: vec![],
                post_token_balances: vec![],
            }),
        );
        match decoder().decode(&failed, &[]).await {
            DecodeOutcome::Undecodable(reason) => assert!(
                reason.contains("status"),
                "the reason names the missing success proof: {reason}"
            ),
            other => panic!("a failed v3 buy must not decode, got {other:?}"),
        }
    }

    /// The real `4vw54B…` buy is a transaction-v0 wire whose swap is
    /// `buy_exact_quote_in_v3`. It has to decode natively from a
    /// status-bearing delivery and stay unclaimed on a status-less one.
    #[tokio::test]
    async fn a_real_v3_buy_decodes_only_from_a_status_bearing_delivery() {
        let wire = include_bytes!("../../tests/fixtures/helius/pumpfun-v3-buy.bin").to_vec();
        let mut alt = include_str!("../../tests/fixtures/helius/pumpfun-v3-buy-alt.txt").lines();
        let table_key = Pubkey::from_str(alt.next().expect("the fixture names its table")).unwrap();
        let addresses: Vec<Pubkey> = alt
            .filter(|line| !line.trim().is_empty())
            .map(|line| Pubkey::from_str(line.trim()).unwrap())
            .collect();
        let table = || AddressLookupTableAccount {
            key: table_key,
            addresses: addresses.clone(),
        };

        // The real wire indexes one lookup table; pre-seed the cache so the
        // decode needs no network.
        let cache = AltCache::shared();
        cache.insert(table());
        let decoder =
            TargetDecoder::new(cache, "http://localhost:8899", Duration::from_millis(50));

        // Derive the expected trade from the wire itself.
        let transaction = crate::helius::frame::decode_wire(&wire).expect("a decodable wire");
        let instructions = flatten(&transaction.message, &[std::sync::Arc::new(table())])
            .expect("the fixture's instructions resolve");
        let instruction = instructions
            .iter()
            .find(|instruction| is_pump_v3_buy(instruction))
            .expect("the fixture carries a v3 buy");
        assert_eq!(instruction.data.len(), 25, "8 discriminator + 17 args");
        assert_eq!(instruction.accounts.len(), 17, "the IDL account list");
        let sol_amount = read_u64(&instruction.data, 8).expect("spendable_quote_in");
        let token_amount = read_u64(&instruction.data, 16).expect("min_tokens_out");
        assert_eq!(sol_amount, 200_000_000);

        let statusless = CopySignal {
            source: SignalSource::Preprocessed,
            slot: Some(478_000_000),
            tx_index: None,
            signature: [0; SIGNATURE_LEN],
            wire: wire.clone(),
            received_at: std::time::Instant::now(),
            status: None,
            meta: None,
        };
        match decoder.decode(&statusless, &[]).await {
            DecodeOutcome::Undecodable(reason) => assert!(
                reason.contains("status"),
                "a status-less delivery must name the missing status: {reason}"
            ),
            other => panic!("a status-less v3 buy must not decode, got {other:?}"),
        }

        let statused = CopySignal {
            source: SignalSource::PreconfHelius,
            status: Some(PreconfStatus::HeliusSuccess),
            ..statusless
        };
        let outcome = decoder.decode(&statused, &[]).await;
        let DecodeOutcome::Intent(intent) = outcome else {
            panic!("the real v3 buy has to decode natively, got {outcome:?}");
        };
        assert!(!intent.via_meta, "the wire itself carries the trade");
        assert_eq!(intent.dex, DexKind::PumpFunLegacy);
        assert_eq!(intent.side, Side::Buy);
        assert_eq!(intent.mint, Some(instruction.accounts[1]));
        assert_eq!(intent.pool, Some(instruction.accounts[5]));
        assert_eq!(intent.wallet, instruction.accounts[8]);
        assert_eq!(intent.sol_amount, Some(sol_amount));
        assert_eq!(intent.token_amount, Some(token_amount));
    }
}
