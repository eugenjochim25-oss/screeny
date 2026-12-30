// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! The hot-path consumer: signal in, signed submission out.
//!
//! Everything the path needs is already in memory when a signal arrives — the
//! blockhash, the priority fee, the pool state and the task rules — so the work
//! between the frame and the POST is: decode, check the kill switch, claim the
//! target transaction, quote, build, sign, send. No simulation, no
//! `getAccountInfo`, no `getLatestBlockhash`.
//!
//! What cannot be done in that window is pushed behind it: the landing tracker,
//! the position hand-over and the rollback of a preconfirmation-based buy run on
//! their own tasks and only ever read the signature of what was sent.
//!
//! # One target transaction, one copy
//!
//! The wallet-watcher path sees the same swap a moment after the streams do.
//! Both ask the shared claim table ([`super::claims`]) before they execute, so
//! the second delivery of a swap finds the claim taken and stands back. A copy
//! that is refused here releases its claim at once: the watcher still sells
//! from the position book a position this engine does not know about.
//!
//! # What may be sold
//!
//! [`CopyEngine::held`] answers from the engine's own ledger first and then from
//! the recent-buy overlay ([`super::overlay`]), which carries the amount our
//! copy-buy really received. A fast target sell or a rollback therefore finds
//! the position before the SQLite book has learned of it.
//!
//! # Two ways out of the native path
//!
//! * A swap no venue builder knows — an aggregator route, a nested call, a
//!   version 1 transaction — is priced and built by the swap routers instead
//!   ([`super::router`]) and sent like any other copy.
//! * A paper task's copy is handed to the paper pipeline as the activity it
//!   mirrors ([`PaperCopy::activity`]), so the paper book records it exactly as
//!   it records a copy of the wallet watcher.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use async_trait::async_trait;
use chrono::Utc;
use dashmap::DashMap;
use serde_json::json;
use tokio::sync::watch;

use crate::chains::solana::constants::SOL_MINT;
use crate::chains::solana::rpc::types::TokenAccountInfo;
use crate::chains::solana::rpc::RpcClientMethods;
use crate::chains::solana::solana_packet::PACKET_DATA_SIZE;
use crate::chains::solana::solana_compute_budget_interface::{
    self as compute_budget, ComputeBudgetInstruction,
};
use crate::chains::solana::solana_sdk::account::Account;
use crate::chains::solana::solana_sdk::commitment_config::CommitmentLevel;
use crate::chains::solana::solana_sdk::hash::Hash;
use crate::chains::solana::solana_sdk::instruction::Instruction;
use crate::chains::solana::solana_sdk::message::{AddressLookupTableAccount, VersionedMessage};
use crate::chains::solana::solana_sdk::pubkey::Pubkey;
use crate::chains::solana::solana_sdk::signature::{Keypair, Signature, Signer};
use crate::chains::solana::solana_sdk::transaction::VersionedTransaction;
use crate::chains::solana::swaps::direct::{
    self, build_plan, quote_with_market, AccountReader, DirectSwapError, DirectSwapIntent,
    DirectSwapResult, PoolMarket, SwapPlan,
};
use crate::logger::{self, LogTag};
use crate::trader::copy::{requested_by_sizing, CopySkip, CopyTask, ExitMode, SizingMode};
use crate::trader::paper::TradingMode;
use crate::trader::MIN_TRADE_SIZE_NATIVE;
use crate::wallets::watch::{ActivityKind, SwapSide, WalletActivity, WatchSource};

use super::caches::rpc_call;
use super::claims::{Claim, ClaimRegistry};
use super::decoder::{CopySwapIntent, DecodeOutcome, DexKind, Side, TargetDecoder};
use super::dedupe::SignatureDedupe;
use super::multihop::{self, MultiHopRoute};
use super::overlay::{RecentBuy, RecentBuys};
use super::router::{
    loaded_tables, routed_dex, with_leading, RouteBuilder, RouteRequest, SwapRouters,
    ROUTE_BUDGET_MS,
};
use super::sender::HeliusSenderClient;
use super::stream::{CopySignal, SignalSource};
use super::telemetry::{LatencyKillSwitch, LatencyRecorder, LatencySample, LiveSlotState};

/// Lamports in one SOL.
pub(super) const LAMPORTS_PER_SOL: f64 = 1_000_000_000.0;

/// How long the consumer waits for a pool to appear in the cache while warming
/// it. Anything longer is a cold path, not a copy.
const MARKET_WAIT: Duration = Duration::from_millis(320);

/// How long the on-demand read of a cold pool may take, for all of its accounts
/// together: the curve and the curve's token account go out at once, the mint
/// and pump's two configuration accounts follow. That is two round trips, and
/// a node that cannot make them is not worth waiting for.
const COLD_FETCH_TIMEOUT: Duration = Duration::from_millis(300);

/// How much slippage a copy takes when the task does not say otherwise.
const DEFAULT_SLIPPAGE_BPS: u16 = 500;

/// How long a routed copy may wait for the lookup tables its route names.
const TABLE_TIMEOUT: Duration = Duration::from_millis(250);

/// How long the router fallback may take for its quote and its build.
const ROUTE_BUDGET: Duration = Duration::from_millis(ROUTE_BUDGET_MS);

/// The compute unit limit a routed copy asks for, at least.
///
/// A route through several pools needs more than a single venue's swap. The
/// limit is a ceiling and not a purchase: the chain charges for the units the
/// route uses.
const ROUTED_COMPUTE_UNITS: u32 = 1_400_000;

/// The compute unit limit a multi-hop copy asks for.
///
/// A chain through three pump.fun venues measured 210,000 units and one through
/// four 240,000, both token accounts included. The limit is a ceiling and not a
/// purchase: the chain charges for the units the swap uses.
const MULTIHOP_COMPUTE_UNITS: u32 = 400_000;

/// A copy task reduced to what the hot path reads.
///
/// The full [`CopyTask`] carries filters, analytics and display state that would
/// only slow the path down; this snapshot is rebuilt whenever the task set
/// changes, so the rules the executor applies are always the current ones.
#[derive(Debug, Clone)]
pub struct TaskSnapshot {
    /// The task's primary key, for logs and the position book.
    pub id: i64,
    /// The target wallet whose trades are mirrored.
    pub wallet: Pubkey,
    /// Whether the task is enabled and not paused.
    pub active: bool,
    /// Whether to simulate instead of sending.
    pub paper: bool,
    /// How a copy is sized from the target's own trade.
    pub sizing: SizingMode,
    /// The most one copy may spend on a buy, in lamports.
    pub cap_lamports: u64,
    /// The slippage tolerance, in basis points.
    pub slippage_bps: u16,
    /// Whether a token may only be bought once.
    pub buy_once_per_token: bool,
    /// The least the target must stake on a buy for the task to copy it, in
    /// lamports; `None` copies a buy of any size.
    pub min_target_lamports: Option<u64>,
    /// Who decides when a position leaves: the target's sells, the task's own
    /// exit rules, or both.
    pub exit_mode: ExitMode,
}

impl TaskSnapshot {
    /// Reduce a stored task to a snapshot, or `None` when its target address is
    /// not a valid base58 key (a task created from garbage cannot be copied).
    pub fn from_task(task: &CopyTask) -> Option<Self> {
        let wallet = Pubkey::from_str(&task.target_address).ok()?;
        Some(Self {
            id: task.id,
            wallet,
            active: task.enabled && task.pause_reason.is_none(),
            paper: task.mode == TradingMode::Paper,
            sizing: task.sizing.clone(),
            cap_lamports: sol_to_lamports(task.max_native_per_trade),
            slippage_bps: pct_to_bps(task.slippage_pct),
            buy_once_per_token: task.buy_once_per_token,
            // The same rule the wallet watcher applies, in whole lamports: a
            // target trade of `lamports` clears a minimum of `minimum` SOL
            // exactly when `lamports >= floor(minimum * 1e9)`.
            min_target_lamports: task
                .min_target_trade_native
                .filter(|minimum| minimum.is_finite() && *minimum > 0.0)
                .map(|minimum| (minimum * LAMPORTS_PER_SOL).floor() as u64)
                .filter(|lamports| *lamports > 0),
            exit_mode: task.exit_mode,
        })
    }

    /// Whether the task may execute.
    pub fn is_runnable(&self) -> bool {
        self.active && self.cap_lamports > 0
    }

    /// What a copy of a target buy spends, in lamports.
    ///
    /// The task's sizing rules decide — a fixed amount, or a share of the target's
    /// trade — and the per-trade cap is only the ceiling. A share needs the
    /// target's size, so a swap whose native amount the signal did not carry is
    /// left to the wallet watcher, which sizes the trade from its own reading,
    /// rather than guessed.
    fn buy_lamports(&self, target_lamports: Option<u64>) -> Result<u64, SkipReason> {
        // A task that copies only trades of a minimum size says so before
        // anything is sized, built or sent: one comparison in memory. A trade
        // whose size the signal did not carry cannot be shown to clear the
        // minimum, so it is left to the wallet watcher, which reads the size
        // itself and applies the same rule.
        if let Some(minimum) = self.min_target_lamports {
            match target_lamports {
                None => {
                    return Err(SkipReason::MissingTargetSize {
                        minimum_lamports: minimum,
                    })
                }
                Some(lamports) if lamports < minimum => {
                    return Err(SkipReason::TargetBelowMinimum {
                        minimum_lamports: minimum,
                    })
                }
                Some(_) => {}
            }
        }
        let target_sol = target_lamports
            .filter(|lamports| *lamports > 0)
            .map(|lamports| lamports as f64 / LAMPORTS_PER_SOL);
        let requested_sol = match (target_sol, &self.sizing) {
            (Some(target_sol), sizing) => {
                requested_by_sizing(sizing, target_sol).map_err(sizing_refusal)?
            }
            (None, SizingMode::Fixed { sol }) => *sol,
            (None, _) => {
                return Err(SkipReason::Sizing(
                    "the target's trade carries no size to take a share of".to_owned(),
                ));
            }
        };
        let cap_sol = self.cap_lamports as f64 / LAMPORTS_PER_SOL;
        let sized_sol = requested_sol.min(cap_sol);
        if !sized_sol.is_finite() || sized_sol < MIN_TRADE_SIZE_NATIVE {
            return Err(sizing_refusal(CopySkip::BelowMinimumSize {
                minimum_sol: MIN_TRADE_SIZE_NATIVE,
            }));
        }
        Ok(sol_to_lamports(sized_sol))
    }
}

/// A sizing refusal as the skip that reports it.
fn sizing_refusal(skip: CopySkip) -> SkipReason {
    let reason = match skip {
        CopySkip::BelowMinimumSize { minimum_sol } => {
            format!("the sized copy is below the minimum trade size of {minimum_sol} SOL")
        }
        other => format!("the task's sizing rules leave nothing to buy with: {other:?}"),
    };
    SkipReason::Sizing(reason)
}

/// Convert a SOL amount to lamports, flooring at zero.
pub fn sol_to_lamports(sol: f64) -> u64 {
    if !sol.is_finite() || sol <= 0.0 {
        return 0;
    }
    (sol * LAMPORTS_PER_SOL).round() as u64
}

/// Convert a percentage to basis points, clamped to the 100 % the engine accepts.
pub fn pct_to_bps(pct: f64) -> u16 {
    if !pct.is_finite() || pct <= 0.0 {
        return DEFAULT_SLIPPAGE_BPS;
    }
    (pct * 100.0).round().clamp(1.0, 10_000.0) as u16
}

/// How far over the target's own fill price a copy would enter, in basis
/// points, or `None` when the two prices cannot be compared.
///
/// The target's price is `target_sol / target_tokens`; ours is
/// `spend / expected_out`. The comparison is exact integer arithmetic — the
/// cross-multiplied products compare the same way without a floating-point
/// division.
pub fn entry_premium_bps(
    target_sol: Option<u64>,
    target_tokens: Option<u64>,
    spend: u64,
    expected_out: u64,
) -> Option<u64> {
    let target_sol = target_sol.filter(|lamports| *lamports > 0)?;
    let target_tokens = target_tokens.filter(|tokens| *tokens > 0)?;
    if spend == 0 || expected_out == 0 {
        return None;
    }
    let ours = u128::from(spend) * u128::from(target_tokens);
    let theirs = u128::from(target_sol) * u128::from(expected_out);
    if ours <= theirs {
        return None;
    }
    Some(u64::try_from((ours - theirs).saturating_mul(10_000) / theirs).unwrap_or(u64::MAX))
}

/// The task set the consumer matches signals against.
///
/// Replaced wholesale rather than mutated: the service rebuilds it from the
/// database when a task is added, paused or removed, and the hot path only reads.
#[derive(Debug)]
pub struct TaskRegistry {
    tasks: ArcSwap<Vec<TaskSnapshot>>,
    revision: AtomicU64,
}

impl TaskRegistry {
    /// An empty registry.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            tasks: ArcSwap::from_pointee(Vec::new()),
            revision: AtomicU64::new(0),
        })
    }

    /// Replace the task set and bump the revision.
    pub fn replace(&self, tasks: Vec<TaskSnapshot>) {
        self.tasks.store(Arc::new(tasks));
        self.revision.fetch_add(1, Ordering::Relaxed);
    }

    /// The current task set.
    pub fn snapshot(&self) -> Arc<Vec<TaskSnapshot>> {
        self.tasks.load_full()
    }

    /// The task mirroring `wallet`, if it may execute.
    pub fn find(&self, wallet: &Pubkey) -> Option<TaskSnapshot> {
        self.snapshot()
            .iter()
            .find(|task| &task.wallet == wallet && task.is_runnable())
            .cloned()
    }

    /// Every wallet a signal can arrive for, deduplicated and in task order.
    pub fn wallets(&self) -> Vec<Pubkey> {
        let mut wallets: Vec<Pubkey> = Vec::new();
        for task in self.snapshot().iter().filter(|task| task.active) {
            if !wallets.contains(&task.wallet) {
                wallets.push(task.wallet);
            }
        }
        wallets
    }

    /// The revision counter, bumped on every replacement.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Relaxed)
    }
}

/// Where a pool the cache does not hold can be read at once.
///
/// The cache's ordinary reader answers at the confirmed commitment, which lags
/// `processed` by a slot or more. The curve of a brand-new pump.fun token --
/// and every account decoding it needs -- is therefore missing exactly when
/// the copy needs it. This source reads them all at `processed` instead, so
/// the native build can go out without a router quote.
#[async_trait]
pub trait ColdMarketSource: Send + Sync {
    /// Read and decode `pool`, or say why it cannot be.
    async fn fetch(&self, pool: &Pubkey) -> Result<Box<dyn PoolMarket>, String>;
}

/// The commitment every read of a cold fetch names. A curve created moments
/// ago exists at `processed` and nowhere else.
const COLD_COMMITMENT: CommitmentLevel = CommitmentLevel::Processed;

/// What a cold fetch reads the chain through.
///
/// The curve of a brand-new token is one account, but decoding it needs the
/// curve's own token account, its mint and pump's two configuration accounts --
/// and a pool this new has all of them at `processed` or none at all. One seam
/// for every read, so a test can hand the fetch a node that hangs, or one that
/// answers with accounts no node holds.
#[async_trait]
trait ColdNode: Send + Sync {
    /// The account at `address`, or `None` when it does not exist.
    async fn account(&self, address: &Pubkey) -> Result<Option<Account>, String>;

    /// The accounts at `addresses`, positionally aligned with the request.
    async fn accounts(&self, addresses: &[Pubkey]) -> Result<Vec<Option<Account>>, String>;

    /// Every token account `owner` holds.
    async fn token_accounts(&self, owner: &Pubkey) -> Result<Vec<TokenAccountInfo>, String>;
}

/// The production node: every read at [`COLD_COMMITMENT`].
struct ProcessedNode;

#[async_trait]
impl ColdNode for ProcessedNode {
    async fn account(&self, address: &Pubkey) -> Result<Option<Account>, String> {
        direct::venue::direct_node("getAccountInfo")
            .map_err(|error| error.to_string())?
            .get_account_with_commitment(address, COLD_COMMITMENT)
            .await
            .map_err(|error| error.to_string())
    }

    async fn accounts(&self, addresses: &[Pubkey]) -> Result<Vec<Option<Account>>, String> {
        direct::venue::direct_node("getMultipleAccounts")
            .map_err(|error| error.to_string())?
            .get_multiple_accounts_with_commitment(addresses, COLD_COMMITMENT)
            .await
            .map_err(|error| error.to_string())
    }

    async fn token_accounts(&self, owner: &Pubkey) -> Result<Vec<TokenAccountInfo>, String> {
        direct::venue::direct_node("getTokenAccountsByOwner")
            .map_err(|error| error.to_string())?
            .get_token_accounts_snapshot_with_commitment(owner, COLD_COMMITMENT)
            .await
            .map(|snapshot| snapshot.accounts)
            .map_err(|error| error.to_string())
    }
}

/// The production source: every account a venue needs, read through one node.
struct NodeColdMarkets {
    node: Arc<dyn ColdNode>,
}

impl NodeColdMarkets {
    fn new() -> Self {
        Self {
            node: Arc::new(ProcessedNode),
        }
    }

    #[cfg(test)]
    fn with_node(node: Arc<dyn ColdNode>) -> Self {
        Self { node }
    }

    /// Decode `pool` from what the cold node holds, or say why it cannot.
    ///
    /// The curve and the token account that names its mint are independent
    /// reads, so they go out together: a pool this new costs one round trip
    /// for both, not two.
    async fn load(&self, pool: &Pubkey) -> Result<Box<dyn PoolMarket>, String> {
        let (account, owned) = tokio::join!(self.node.account(pool), self.node.token_accounts(pool));
        let account = account?.ok_or_else(|| format!("the pool account {pool} does not exist"))?;
        direct::load_market(
            pool,
            &ColdAccounts {
                pool: *pool,
                account,
                owned,
                node: Arc::clone(&self.node),
            },
        )
        .await
        .map_err(|error| error.to_string())
    }
}

#[async_trait]
impl ColdMarketSource for NodeColdMarkets {
    async fn fetch(&self, pool: &Pubkey) -> Result<Box<dyn PoolMarket>, String> {
        // One budget for the whole fetch, not one per read: a node that answers
        // the curve and then stalls on the mint must cost the same as a node
        // that stalls at once.
        tokio::time::timeout(COLD_FETCH_TIMEOUT, self.load(pool))
            .await
            .map_err(|_| {
                format!(
                    "the cold fetch of {pool} was not answered within {} ms",
                    COLD_FETCH_TIMEOUT.as_millis()
                )
            })?
    }
}

/// The account reader a cold fetch hands to `load_market`: the curve and the
/// curve's token accounts come from the fetch itself, every other address from
/// the cold node.
struct ColdAccounts {
    pool: Pubkey,
    account: Account,
    owned: Result<Vec<TokenAccountInfo>, String>,
    node: Arc<dyn ColdNode>,
}

#[async_trait]
impl AccountReader for ColdAccounts {
    async fn read_accounts(
        &self,
        addresses: &[Pubkey],
    ) -> DirectSwapResult<Vec<Option<Account>>> {
        let rest: Vec<Pubkey> = addresses
            .iter()
            .copied()
            .filter(|address| *address != self.pool)
            .collect();
        let mut fetched = if rest.is_empty() {
            Vec::new()
        } else {
            let fetched = self
                .node
                .accounts(&rest)
                .await
                .map_err(|detail| DirectSwapError::AccountUnavailable {
                    address: rest[0],
                    detail,
                })?;
            if fetched.len() != rest.len() {
                return Err(DirectSwapError::AccountUnavailable {
                    address: rest[0],
                    detail: format!(
                        "the node answered {} accounts for {} addresses",
                        fetched.len(),
                        rest.len()
                    ),
                });
            }
            fetched
        };
        Ok(addresses
            .iter()
            .map(|address| {
                if *address == self.pool {
                    Some(self.account.clone())
                } else {
                    fetched.remove(0)
                }
            })
            .collect())
    }

    async fn token_accounts_of(
        &self,
        owner: &Pubkey,
    ) -> DirectSwapResult<Vec<TokenAccountInfo>> {
        if *owner == self.pool {
            return self
                .owned
                .clone()
                .map_err(|detail| DirectSwapError::AccountUnavailable {
                    address: self.pool,
                    detail,
                });
        }
        self.node
            .token_accounts(owner)
            .await
            .map_err(|detail| DirectSwapError::AccountUnavailable {
                address: *owner,
                detail,
            })
    }
}

/// Removes a pool from the loading set however the warm ends: a cancelled
/// resolve must not leave the pool marked as loading forever.
struct LoadingGuard<'a> {
    loading: &'a Mutex<HashSet<Pubkey>>,
    pool: Pubkey,
}

impl Drop for LoadingGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut loading) = self.loading.lock() {
            loading.remove(&self.pool);
        }
    }
}

/// An in-memory pool-state cache for the swap engine.
///
/// A `PoolMarket` is the decoded pool: reserves, mints and the venue's own swap
/// builder. Loading one costs an RPC read, so it happens once per pool, off the
/// hot path, and re-quoting afterwards is pure arithmetic.
pub struct MarketCache {
    markets: DashMap<Pubkey, Arc<dyn PoolMarket>>,
    loading: Mutex<HashSet<Pubkey>>,
    /// Who reads pool accounts while a cold pool is warmed: the RPC node in
    /// production.
    reader: Arc<dyn AccountReader>,
    /// Who answers a pool the cache does not hold at `processed`, without
    /// waiting for the confirmed reader.
    cold: Option<Arc<dyn ColdMarketSource>>,
}

impl Default for MarketCache {
    fn default() -> Self {
        Self::with_cold(
            Arc::new(direct::NodeAccounts),
            Some(Arc::new(NodeColdMarkets::new())),
        )
    }
}

impl MarketCache {
    /// An empty cache, warmed over the RPC node.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// An empty cache whose cold pools are read through `reader`.
    pub fn with_reader(reader: Arc<dyn AccountReader>) -> Self {
        Self {
            markets: DashMap::new(),
            loading: Mutex::new(HashSet::new()),
            reader,
            cold: None,
        }
    }

    /// An empty cache that answers a pool it does not hold through `cold`.
    pub fn with_cold(
        reader: Arc<dyn AccountReader>,
        cold: Option<Arc<dyn ColdMarketSource>>,
    ) -> Self {
        Self {
            markets: DashMap::new(),
            loading: Mutex::new(HashSet::new()),
            reader,
            cold,
        }
    }

    /// A pool already decoded.
    pub fn get(&self, pool: &Pubkey) -> Option<Arc<dyn PoolMarket>> {
        self.markets.get(pool).map(|entry| Arc::clone(&entry))
    }

    /// How many pools are cached.
    pub fn len(&self) -> usize {
        self.markets.len()
    }

    /// Whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.markets.is_empty()
    }

    /// Remember a decoded pool.
    pub fn insert(&self, market: Box<dyn PoolMarket>) {
        self.markets.insert(market.pool(), Arc::from(market));
    }

    /// Load `pool` into the cache unless it is already there, and answer with
    /// how long the on-demand fetch took when one was needed.
    ///
    /// Concurrent callers do not duplicate the read: the first one marks the pool
    /// as loading and the others return immediately, which is what keeps a burst
    /// of signals for one new pool from turning into a burst of RPC reads.
    pub async fn warm(&self, pool: &Pubkey) -> Result<Option<u64>, String> {
        if self.markets.contains_key(pool) {
            return Ok(None);
        }
        {
            let mut loading = self
                .loading
                .lock()
                .map_err(|_| "the market loading set is poisoned".to_owned())?;
            if !loading.insert(*pool) {
                return Ok(None);
            }
        }
        let _guard = LoadingGuard {
            loading: &self.loading,
            pool: *pool,
        };

        if let Some(cold) = &self.cold {
            let started = Instant::now();
            let market = cold.fetch(pool).await?;
            let fetch_ms = elapsed_ms(started);
            self.insert(market);
            return Ok(Some(fetch_ms));
        }

        match direct::load_market(pool, self.reader.as_ref()).await {
            Ok(market) => {
                self.insert(market);
                Ok(None)
            }
            Err(error) => Err(error.to_string()),
        }
    }

    /// The pool, how long an on-demand fetch took when one was needed, and —
    /// when the pool is still not there — why.
    ///
    /// A zero wait starts the load in the background and gives up at once: the
    /// signal that found the pool cold is not worth waiting for, but the next one
    /// for the same pool must find it warm.
    pub async fn resolve_timed(
        self: &Arc<Self>,
        pool: &Pubkey,
        wait: Duration,
    ) -> (Option<Arc<dyn PoolMarket>>, Option<u64>, Option<String>) {
        if let Some(market) = self.get(pool) {
            return (Some(market), None, None);
        }
        if wait.is_zero() {
            let cache = Arc::clone(self);
            let pool = *pool;
            tokio::spawn(async move {
                let _ = cache.warm(&pool).await;
            });
            return (None, None, Some("the pool is not in the cache yet".to_owned()));
        }
        match tokio::time::timeout(wait, self.warm(pool)).await {
            Ok(Ok(fetch_ms)) => {
                let market = self.get(pool);
                let why = market
                    .is_none()
                    .then(|| "another signal is already loading this pool".to_owned());
                (market, fetch_ms, why)
            }
            // A failed load may still have been populated by a concurrent warm.
            Ok(Err(error)) => (self.get(pool), None, Some(error)),
            Err(_) => (
                self.get(pool),
                None,
                Some(format!(
                    "the pool was not loaded within {} ms",
                    wait.as_millis()
                )),
            ),
        }
    }

    /// The pool, loading it if the caller is willing to wait.
    pub async fn resolve(
        self: &Arc<Self>,
        pool: &Pubkey,
        wait: Duration,
    ) -> Option<Arc<dyn PoolMarket>> {
        self.resolve_timed(pool, wait).await.0
    }
}

/// A position the copy submitted, as far as the fast path knows it.
#[derive(Debug, Clone)]
pub struct OpenPosition {
    /// The task that opened it.
    pub task_id: i64,
    /// The token held.
    pub mint: Pubkey,
    /// The pool it was bought from, when a venue built the swap. A routed
    /// copy names no pool.
    pub pool: Option<Pubkey>,
    /// The venue, for the exit's compute budget.
    pub dex: DexKind,
    /// The token amount: the quoted minimum until the landing reported what the
    /// buy really received.
    pub amount: u64,
    /// The signature of the buy.
    pub signature: String,
    /// When the buy was submitted.
    pub opened_at: Instant,
}

/// The fast path's own position ledger.
///
/// It is deliberately not the SQLite book: the hot path may not wait on a write,
/// and the book stays the only record of a landed position. This map answers the
/// one question the exit path needs — how much of the token this copy still
/// holds — without an RPC round trip.
#[derive(Debug, Default)]
pub struct OpenPositions {
    positions: DashMap<(i64, Pubkey), OpenPosition>,
}

impl OpenPositions {
    /// An empty ledger.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Record a submitted buy.
    pub fn insert(&self, position: OpenPosition) {
        self.positions
            .insert((position.task_id, position.mint), position);
    }

    /// The position for a task and mint.
    pub fn get(&self, task_id: i64, mint: &Pubkey) -> Option<OpenPosition> {
        self.positions
            .get(&(task_id, *mint))
            .map(|entry| entry.value().clone())
    }

    /// Forget a position that was closed.
    pub fn remove(&self, task_id: i64, mint: &Pubkey) -> Option<OpenPosition> {
        self.positions
            .remove(&(task_id, *mint))
            .map(|(_, value)| value)
    }

    /// Forget the position only when it was opened by `signature`.
    ///
    /// A landing report names the buy it belongs to; a newer buy of the same
    /// token must not be dropped on an older buy's account.
    pub fn remove_if(&self, task_id: i64, mint: &Pubkey, signature: &str) -> bool {
        self.positions
            .remove_if(&(task_id, *mint), |_, position| {
                position.signature == signature
            })
            .is_some()
    }

    /// Replace the quoted minimum of the buy `signature` with what it received.
    pub fn refine(&self, task_id: i64, mint: &Pubkey, signature: &str, received: u64) {
        if let Some(mut entry) = self.positions.get_mut(&(task_id, *mint)) {
            if entry.signature == signature && received > 0 {
                entry.amount = received;
            }
        }
    }

    /// How many positions are open.
    pub fn len(&self) -> usize {
        self.positions.len()
    }

    /// Whether nothing is open.
    pub fn is_empty(&self) -> bool {
        self.positions.is_empty()
    }

    /// Every open position, for reconciliation.
    pub fn all(&self) -> Vec<OpenPosition> {
        self.positions
            .iter()
            .map(|entry| entry.value().clone())
            .collect()
    }
}

/// What a task holds of a token, as far as the copy paths know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    /// The pool the token was bought from, when a venue built the swap. A
    /// position bought through a router names none, and its exit is routed too.
    pub pool: Option<Pubkey>,
    /// The venue, for the exit's compute budget.
    pub dex: DexKind,
    /// The token amount, in the mint's base units.
    pub amount: u64,
    /// The signature of the buy.
    pub signature: String,
}

/// Why a signal did not become a copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    /// Nothing usable in the signal.
    Undecodable(String),
    /// A lookup table still has to be fetched.
    AltPending(String),
    /// The trading wallet has no active task.
    NoTask,
    /// The signature was already claimed by another stream.
    AlreadyClaimed,
    /// Another copy path is executing this target transaction right now.
    ClaimHeld,
    /// Another copy path already executed this target transaction.
    CopiedElsewhere,
    /// The kill switch refused it.
    Latency(String),
    /// The pool is not in the cache, and could not be loaded. The reason
    /// travels with the skip, so the signal line says whether the account is
    /// missing, unreadable, or simply not answered in time.
    ColdPool(String),
    /// The pool has no quotable market for this pair.
    NoMarket(String),
    /// The quote or the build failed.
    BuildFailed(String),
    /// The swap routers could not build the copy either.
    RouteFailed(String),
    /// A sell arrived for a token this copy does not hold.
    NothingToSell,
    /// The target sold, and the task owns its exits: the sell is not mirrored.
    ExitModeDisabled,
    /// The task's sizing rules leave no amount to buy with.
    Sizing(String),
    /// The signal did not carry what the target staked on its buy, so the
    /// task's target minimum cannot be checked on the fast path.
    MissingTargetSize { minimum_lamports: u64 },
    /// The target staked less on its buy than the task copies.
    TargetBelowMinimum { minimum_lamports: u64 },
    /// Our entry would pay more over the target's own fill price than the
    /// configured premium allows.
    EntryPremiumTooHigh { premium_bps: u64 },
    /// The entry premium is configured, but this buy cannot be measured
    /// against the target's fill, so nothing bounds what the copy pays.
    UnmeasuredEntry(String),
    /// The task owns its exits, and the positions book has no place for the
    /// buy: the token already has an open round, every trading slot is taken,
    /// or the store is not open. A buy that cannot be booked is not sent.
    BookUnavailable(String),
}

impl SkipReason {
    /// The compact identifier a log line uses, so a refusal can be counted and
    /// grepped without parsing prose.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Undecodable(_) => "unparsed",
            Self::AltPending(_) => "alt_pending",
            Self::NoTask => "no_task",
            Self::AlreadyClaimed => "already_claimed",
            Self::ClaimHeld => "claim_held",
            Self::CopiedElsewhere => "copied_elsewhere",
            Self::Latency(_) => "kill_switch",
            Self::ColdPool(_) => "cold_pool",
            Self::NoMarket(_) => "no_market",
            Self::BuildFailed(_) => "build_failed",
            Self::RouteFailed(_) => "route_failed",
            Self::NothingToSell => "nothing_to_sell",
            Self::ExitModeDisabled => "exit_mode_disabled",
            Self::Sizing(_) => "sizing",
            Self::MissingTargetSize { .. } => "missing_buy_lamports",
            Self::TargetBelowMinimum { .. } => "below_min_sol",
            Self::EntryPremiumTooHigh { .. } => "entry_premium_too_high",
            Self::UnmeasuredEntry(_) => "unmeasured_entry",
            Self::BookUnavailable(_) => "book_unavailable",
        }
    }

    /// The human detail the variant carries, when it carries one.
    pub fn detail(&self) -> Option<&str> {
        match self {
            Self::Undecodable(detail)
            | Self::AltPending(detail)
            | Self::Latency(detail)
            | Self::NoMarket(detail)
            | Self::BuildFailed(detail)
            | Self::RouteFailed(detail)
            | Self::Sizing(detail)
            | Self::UnmeasuredEntry(detail)
            | Self::BookUnavailable(detail)
            | Self::ColdPool(detail) => Some(detail),
            Self::NoTask
            | Self::AlreadyClaimed
            | Self::ClaimHeld
            | Self::CopiedElsewhere
            | Self::NothingToSell
            | Self::ExitModeDisabled
            | Self::MissingTargetSize { .. }
            | Self::TargetBelowMinimum { .. }
            | Self::EntryPremiumTooHigh { .. } => None,
        }
    }
}

/// A paper task's copy: the swap as the wallet watcher would have reported it.
///
/// Nothing is sent. The paper pipeline takes this activity and records the copy
/// it stands for in the paper book, with its own quote, its own sizing rules and
/// its own P&L, exactly as it records a copy that arrived over the watcher.
#[derive(Debug, Clone)]
pub struct PaperCopy {
    /// The task that produced it.
    pub task_id: i64,
    /// The wallet whose trade it mirrors.
    pub wallet: Pubkey,
    /// The target transaction.
    pub target_signature: String,
    /// The slot the target traded in.
    pub slot: u64,
    /// The token traded.
    pub mint: Pubkey,
    /// The venue of the target's swap.
    pub dex: DexKind,
    /// The direction.
    pub side: Side,
    /// The SOL the target spent on a buy; `0.0` for a sell.
    pub target_sol: f64,
    /// The token amount the target moved, in whole units when the mint's
    /// decimals are known and `0.0` otherwise.
    pub target_tokens: f64,
    /// The measured latency.
    pub latency: LatencySample,
}

impl PaperCopy {
    /// The swap as an activity of the target wallet, addressed to the task.
    pub fn activity(&self) -> WalletActivity {
        let now = Utc::now();
        // A price is only reported when both sides of the swap are known in
        // whole units; otherwise the paper pipeline quotes its own fill.
        let price_native = (self.target_sol > 0.0 && self.target_tokens > 0.0)
            .then(|| self.target_sol / self.target_tokens);
        let side = match self.side {
            Side::Buy => SwapSide::Buy,
            Side::Sell => SwapSide::Sell,
        };
        WalletActivity {
            subject: self.wallet.to_string(),
            signature: self.target_signature.clone(),
            slot: self.slot,
            block_time: None,
            detected_at: now,
            decoded_at: now,
            success: true,
            kind: ActivityKind::Swap {
                mint: self.mint.to_string(),
                side,
                native_amount: self.target_sol,
                token_amount: self.target_tokens,
                venue: Some(self.dex.id().to_owned()),
                price_native,
            },
            sources: vec![WatchSource::Copy {
                task_id: self.task_id,
            }],
            backfill: false,
            // The fast path's arrival distance, in slots: the paper pipeline
            // records it with the copy, as the dashboard shows the watcher's.
            slot_delta: self.latency.slot_delta,
        }
    }
}

/// What happened to one signal.
#[derive(Debug, Clone)]
pub enum CopyOutcome {
    /// A live copy was submitted.
    Submitted {
        /// The task that produced it.
        task_id: i64,
        /// The copy's own signature.
        signature: String,
        /// The token bought or sold.
        mint: Pubkey,
        /// The direction.
        side: Side,
        /// The token amount involved.
        amount: u64,
        /// The measured latency.
        latency: LatencySample,
        /// What the copy ledger is told about the trade this copy mirrors.
        mirrored: MirroredTrade,
        /// How long the on-demand fetch of a cold pool took, when one was
        /// needed before this copy could be built.
        cold_pool_fetch_ms: Option<u64>,
    },
    /// A paper task's copy, waiting for the paper pipeline to record it.
    Paper(PaperCopy),
    /// The signal was refused.
    Skipped(SkipReason),
}

/// What the copy ledger needs to know about the trade a submitted copy mirrors.
#[derive(Debug, Clone)]
pub struct MirroredTrade {
    /// The wallet that traded.
    pub wallet: Pubkey,
    /// The target's own trade, for a copy that mirrors one. `None` for a
    /// rollback: nothing on the target side asked for it.
    pub target: Option<TargetTrade>,
    /// What our copy spent on a buy, in lamports. A sell spends none.
    pub spent: u64,
}

/// The target's trade a copy mirrors, as the copy ledger shows it.
#[derive(Debug, Clone, Copy)]
pub struct TargetTrade {
    /// What the target put into a buy or took out of a sell, in SOL. A buy whose
    /// SOL side its transaction does not tell is shown at the task's cap, as the
    /// paper pipeline shows it.
    pub sol: f64,
    /// What the target bought or sold, in whole tokens; `0.0` when the mint's
    /// decimals are unknown.
    pub tokens: f64,
}

/// The rules an exit follows when the target fails after the copy landed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollbackDecision {
    /// Keep the position.
    Keep,
    /// Sell it back immediately.
    Exit,
}

/// Whether a landed copy must be rolled back.
///
/// Only a buy that was mirrored from a preconfirmation or a preprocessed
/// observation can be wrong: it was executed before the target's own landing was
/// known. A buy mirrored from the reconciliation stream already knows the target
/// landed, so it is never rolled back.
pub fn rollback_decision(
    source: SignalSource,
    auto_exit: bool,
    target_failed: bool,
    confirmed_within_timeout: bool,
) -> RollbackDecision {
    if !auto_exit {
        return RollbackDecision::Keep;
    }
    let speculative = matches!(
        source,
        SignalSource::PreconfHelius | SignalSource::PreconfBam | SignalSource::Preprocessed
    );
    if !speculative {
        return RollbackDecision::Keep;
    }
    if target_failed || !confirmed_within_timeout {
        RollbackDecision::Exit
    } else {
        RollbackDecision::Keep
    }
}

/// The submission budget per side. A sell matters more than a buy: a copy that
/// never lands costs nothing, a position that cannot be exited costs money.
pub fn retry_budget(side: Side) -> u8 {
    match side {
        Side::Buy => 2,
        Side::Sell => 3,
    }
}

/// The rules the engine follows beyond what a task of its own says.
#[derive(Debug, Clone, Copy)]
pub struct EngineSettings {
    /// Whether a preconfirmation copy is rolled back when the target fails.
    pub auto_exit_on_target_fail: bool,
    /// Whether a swap no native venue builder knows is built by the swap routers.
    pub allow_router_fallback: bool,
    /// The most a copy-buy may pay over the target's own fill, in percent of
    /// its price. A copy that would enter higher is skipped and its claim
    /// completed, so the wallet watcher stands down too. Negative or
    /// non-finite turns the guard off.
    pub max_entry_premium_pct: f64,
    /// The latency kill switch, measured against the live slot clock.
    pub kill_switch: LatencyKillSwitch,
}

impl Default for EngineSettings {
    fn default() -> Self {
        Self {
            auto_exit_on_target_fail: true,
            allow_router_fallback: true,
            max_entry_premium_pct: 15.0,
            kill_switch: LatencyKillSwitch::default(),
        }
    }
}

/// How a signed copy leaves the engine.
///
/// The seam is a trait so the engine can be exercised without a Sender endpoint.
/// The production submitter is [`HeliusSenderClient`], which rebroadcasts a copy
/// on the chain's slot lifecycle events instead of on a fixed timer.
#[async_trait]
pub trait Submitter: Send + Sync {
    /// Submit `transaction`, rebroadcasting at most `attempts` times in all, and
    /// answer with its signature.
    async fn submit(
        &self,
        transaction: &VersionedTransaction,
        attempts: u8,
    ) -> Result<String, String>;
}

/// The production submitter.
struct SenderSubmit {
    sender: HeliusSenderClient,
    live_slots: Arc<LiveSlotState>,
}

#[async_trait]
impl Submitter for SenderSubmit {
    async fn submit(
        &self,
        transaction: &VersionedTransaction,
        attempts: u8,
    ) -> Result<String, String> {
        self.sender
            .send_with_limit_on(transaction, attempts, &self.live_slots)
            .await
            .map_err(|error| error.to_string())
    }
}

/// A built copy, waiting for its signature.
enum Draft {
    /// The target's own swap, built against a cached pool. The Sender
    /// instructions are put in front when the copy is signed.
    Native {
        /// The pool the copy swaps on.
        pool: Pubkey,
        /// The venue, for the compute budget.
        dex: DexKind,
        /// The token amount the copy is guaranteed to receive, or that it spends.
        tokens: u64,
        /// What the quote expects the copy to receive, before slippage.
        expected_out: u64,
        /// How long the on-demand fetch of the pool took, when one was needed.
        cold_pool_fetch_ms: Option<u64>,
        instructions: Vec<Instruction>,
    },
    /// A route a swap router built, already carrying the Sender instructions and
    /// the cached blockhash.
    Routed {
        /// The token amount the copy is guaranteed to receive, or that it spends.
        tokens: u64,
        /// What the route quoted as its output.
        expected_out: u64,
        transaction: VersionedTransaction,
    },
    /// The target's own multi-hop route, rebuilt for our wallet through
    /// pump.fun's AMM. It already carries the Sender instructions and the
    /// cached blockhash.
    ///
    /// No aggregator quotes such a route, so nothing here says how many tokens
    /// the copy receives: the ledger learns the amount from the chain.
    MultiHop { transaction: VersionedTransaction },
}

impl Draft {
    /// The pool the copy swaps on, when a venue built it.
    fn pool(&self) -> Option<Pubkey> {
        match self {
            Self::Native { pool, .. } => Some(*pool),
            Self::Routed { .. } | Self::MultiHop { .. } => None,
        }
    }

    /// The venue the copy is recorded under.
    fn dex(&self) -> DexKind {
        match self {
            Self::Native { dex, .. } => *dex,
            Self::Routed { .. } => routed_dex(),
            Self::MultiHop { .. } => DexKind::Axiom,
        }
    }

    /// The token amount the copy is guaranteed to receive, or that it spends.
    fn tokens(&self) -> u64 {
        match self {
            Self::Native { tokens, .. } | Self::Routed { tokens, .. } => *tokens,
            Self::MultiHop { .. } => 0,
        }
    }

    /// What the copy expects to receive, before slippage.
    fn expected_out(&self) -> u64 {
        match self {
            Self::Native { expected_out, .. } | Self::Routed { expected_out, .. } => *expected_out,
            Self::MultiHop { .. } => 0,
        }
    }

    /// How long the on-demand fetch of the pool took, when one was needed.
    fn cold_pool_fetch_ms(&self) -> Option<u64> {
        match self {
            Self::Native {
                cold_pool_fetch_ms, ..
            } => *cold_pool_fetch_ms,
            Self::Routed { .. } | Self::MultiHop { .. } => None,
        }
    }
}

/// A copy that left the engine.
struct Sent {
    /// The copy's own signature.
    signature: String,
    /// How long the Sender round trip took.
    rtt_ms: u64,
    /// How long building and signing took.
    build_us: u64,
}

/// Milliseconds since `started`.
fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis() as u64
}

/// A raw token amount in whole units. Without the mint's decimals the amount
/// cannot be converted, and `0.0` says so rather than guessing.
fn whole_units(raw: u64, decimals: Option<u8>) -> f64 {
    let Some(decimals) = decimals else {
        return 0.0;
    };
    raw as f64 / 10f64.powi(i32::from(decimals))
}

/// A copy-buy's place in the positions book, held from before the send until
/// the buy is settled.
///
/// Only a task that owns its exits books what the fast path bought. The place
/// itself lives in the positions system; this is what the engine needs to turn
/// it into a round once the chain confirms the buy.
struct Reservation {
    book: crate::positions::operations::CopyBuyReservation,
    /// The wallet whose buy was copied.
    wallet: Pubkey,
    /// What the copy spent, in lamports.
    spent: u64,
    /// The copy's own buy transaction.
    signature: String,
}

/// The consumer.
pub struct CopyEngine {
    /// The runtime whose caches and Sender this engine uses.
    pub runtime: Arc<super::HeliusRuntime>,
    /// The target decoder.
    pub decoder: TargetDecoder,
    /// The pool-state cache.
    pub markets: Arc<MarketCache>,
    /// The task rules.
    pub tasks: Arc<TaskRegistry>,
    /// The signature table shared with the streams.
    pub dedupe: Arc<SignatureDedupe>,
    /// The rules that are not a task's own.
    pub settings: EngineSettings,
    /// Recent latency samples.
    pub recorder: LatencyRecorder,
    /// Positions this engine submitted and still holds.
    pub positions: Arc<OpenPositions>,
    /// The keypair every copy is signed with.
    pub payer: Arc<Keypair>,
    /// The claim table shared with the wallet-watcher path.
    claims: Arc<ClaimRegistry>,
    /// The landed buys of the last minute, shared by every engine of the process.
    recent: Arc<RecentBuys>,
    /// The places in the positions book that copy-buys of tasks owning their
    /// exits hold until they are settled.
    reservations: DashMap<(i64, Pubkey), Reservation>,
    /// The router fallback.
    routes: Arc<dyn RouteBuilder>,
    /// How a signed copy leaves the engine.
    submitter: Arc<dyn Submitter>,
}

impl CopyEngine {
    /// Build an engine over a started runtime.
    ///
    /// The claim table and the recent-buy overlay are the ones every copy path
    /// of this process shares, so an engine that is rebuilt while positions are
    /// open still finds their landings.
    pub fn new(
        runtime: Arc<super::HeliusRuntime>,
        decoder: TargetDecoder,
        tasks: Arc<TaskRegistry>,
        dedupe: Arc<SignatureDedupe>,
        payer: Arc<Keypair>,
        settings: EngineSettings,
    ) -> Arc<Self> {
        let recorder_capacity = settings.kill_switch.max_processing_ms as usize;
        let submitter = Arc::new(SenderSubmit {
            sender: runtime.sender.clone(),
            live_slots: Arc::clone(&runtime.live_slots),
        });
        Arc::new(Self {
            runtime,
            decoder,
            markets: MarketCache::new(),
            tasks,
            dedupe,
            settings,
            recorder: LatencyRecorder::new(recorder_capacity.max(64)),
            positions: OpenPositions::new(),
            payer,
            claims: ClaimRegistry::shared(),
            recent: RecentBuys::shared(),
            reservations: DashMap::new(),
            routes: Arc::new(SwapRouters),
            submitter,
        })
    }

    /// Handle one signal.
    ///
    /// The whole live path is measured: decode, then build-and-sign, then the
    /// Sender round trip. The sample is recorded whether the copy succeeded or
    /// not, because a refused copy's latency is what the kill switch is tuned on.
    ///
    /// The signal's slot moves the live clock only once the decision is made.
    /// Measured against the clock as it was before the signal arrived, the
    /// decision says whether the copy is on time; measured after, every signal
    /// would look current.
    pub async fn handle(&self, signal: CopySignal) -> CopyOutcome {
        let outcome = self.process(&signal).await;
        if let Some(slot) = signal.slot {
            self.runtime.live_slots.observe_slot(slot);
        }
        outcome
    }

    async fn process(&self, signal: &CopySignal) -> CopyOutcome {
        let started = Instant::now();
        let wallets = self.tasks.wallets();
        let decoded = self.decoder.decode(signal, &wallets).await;
        let decode_us = started.elapsed().as_micros() as u64;

        let intent = match decoded {
            DecodeOutcome::Intent(intent) => *intent,
            DecodeOutcome::Undecodable(reason) => {
                return CopyOutcome::Skipped(SkipReason::Undecodable(reason))
            }
            DecodeOutcome::AltPending(reason) => {
                return CopyOutcome::Skipped(SkipReason::AltPending(reason))
            }
        };

        let Some(task) = self.tasks.find(&intent.wallet) else {
            return CopyOutcome::Skipped(SkipReason::NoTask);
        };

        // A paper copy sends nothing, so it takes no claim here: the paper
        // pipeline refuses a second recording of the same swap itself.
        if task.paper {
            return self.paper(&intent, &task, decode_us, started).await;
        }

        let live = &self.runtime.live_slots;
        let verdict = self.settings.kill_switch.check_live(
            intent.target_slot.unwrap_or_else(|| live.current_slot()),
            live,
            elapsed_ms(started),
        );
        if !verdict.is_proceed() {
            return CopyOutcome::Skipped(SkipReason::Latency(verdict.reason().unwrap_or_default()));
        }

        // The claim shared with the wallet watcher comes first. A watcher that
        // is executing this very swap holds it for milliseconds; one that has
        // executed it holds it for minutes, and there is nothing left to copy.
        match self.claims.claim(task.id, intent.signature) {
            Claim::Acquired => {}
            Claim::PendingElsewhere => return CopyOutcome::Skipped(SkipReason::ClaimHeld),
            Claim::Complete => {
                // The target's sell was copied already, by the watcher or by an
                // earlier engine: nothing of the position is left to sell.
                if intent.side == Side::Sell {
                    if let Some(mint) = intent.mint {
                        self.forget(task.id, &mint);
                    }
                }
                return CopyOutcome::Skipped(SkipReason::CopiedElsewhere);
            }
        }

        // The stream's own table comes second. It is claimed only once a task
        // and an executable intent exist: claiming at the signal level would let
        // an undecodable preconfirmation frame shadow the reconciliation
        // delivery that can actually be executed.
        if !self.dedupe.claim(intent.signature) {
            self.claims.release(task.id, intent.signature);
            return CopyOutcome::Skipped(SkipReason::AlreadyClaimed);
        }

        let outcome = match intent.side {
            Side::Buy => self.buy(&intent, &task, decode_us, started).await,
            Side::Sell => self.sell(&intent, &task, decode_us, started).await,
        };
        match &outcome {
            CopyOutcome::Submitted { .. } => self.claims.complete(task.id, intent.signature),
            // A buy refused for its entry premium is not handed back: the
            // target's swap was seen and deliberately not copied, and the
            // watcher must not execute it a second later at the same price.
            CopyOutcome::Skipped(SkipReason::EntryPremiumTooHigh { .. }) => {
                self.claims.complete(task.id, intent.signature)
            }
            // A refused copy hands the swap back in both tables: the watcher may
            // still copy it from a position this engine does not know about, and
            // a later delivery that can actually be executed — the LaserStream
            // frame of a swap whose pool was cold — gets its own turn.
            _ => {
                self.claims.release(task.id, intent.signature);
                self.dedupe.release(intent.signature);
            }
        }
        outcome
    }

    /// Mirror a buy.
    async fn buy(
        &self,
        intent: &CopySwapIntent,
        task: &TaskSnapshot,
        decode_us: u64,
        started: Instant,
    ) -> CopyOutcome {
        // What our fill would cost against what the target itself paid. The
        // target is already out of the pool; paying far over its price is how a
        // copied buy turns into a loss before it is even sent. A buy whose
        // price cannot be compared at all is refused for the same reason: with
        // the guard on, nothing would bound what the copy pays.
        //
        // A multi-hop route is the exception. No aggregator quotes it, and the
        // router's wire carries no token amount, so there is nothing to
        // compare: the DEV wallets' hop chains are copied without the guard.
        let max_bps = (self.settings.max_entry_premium_pct * 100.0).round();
        let guarded = max_bps.is_finite() && max_bps >= 0.0 && intent.route.is_none();
        let target_priced = intent.sol_amount.is_some_and(|lamports| lamports > 0)
            && intent.token_amount.is_some_and(|tokens| tokens > 0);
        if guarded && !target_priced {
            return CopyOutcome::Skipped(SkipReason::UnmeasuredEntry(
                "the signal does not carry both sides of the target's buy".to_owned(),
            ));
        }

        let (mint, draft, spent) = match self.draft_buy(intent, task).await {
            Ok(built) => built,
            Err(reason) => return CopyOutcome::Skipped(reason),
        };
        if guarded && draft.expected_out() == 0 {
            return CopyOutcome::Skipped(SkipReason::UnmeasuredEntry(
                "the quote answers no tokens for this buy".to_owned(),
            ));
        }
        if let Some(premium_bps) = entry_premium_bps(
            intent.sol_amount,
            intent.token_amount,
            spent,
            draft.expected_out(),
        ) {
            if guarded && premium_bps as f64 > max_bps {
                return CopyOutcome::Skipped(SkipReason::EntryPremiumTooHigh { premium_bps });
            }
        }

        // A task that owns its exits books what it buys, so the buy takes the
        // token's place in the positions book before it goes out: a buy that
        // could not be booked must not be sent. Dropping the reservation gives
        // the place back, which is what a refused send does.
        let reservation = if task.exit_mode == ExitMode::BuyOnly {
            match crate::positions::operations::reserve_copy_buy(&mint.to_string()).await {
                Ok(book) => Some(Reservation {
                    book,
                    wallet: task.wallet,
                    spent,
                    signature: String::new(),
                }),
                Err(refusal) => {
                    return CopyOutcome::Skipped(SkipReason::BookUnavailable(match refusal {
                        crate::positions::operations::ReserveRefusal::OpenRound => {
                            "the positions book already holds this token".to_owned()
                        }
                        crate::positions::operations::ReserveRefusal::NoSlot => {
                            "every trading slot is taken".to_owned()
                        }
                        crate::positions::operations::ReserveRefusal::Store(error) => {
                            format!("the positions store is not open: {error}")
                        }
                    }))
                }
            }
        } else {
            None
        };

        let cold_pool_fetch_ms = draft.cold_pool_fetch_ms();
        let (pool, dex, tokens) = (draft.pool(), draft.dex(), draft.tokens());
        match self.send(draft, retry_budget(Side::Buy)).await {
            Ok(sent) => {
                let latency = self.submitted_latency(intent, decode_us, started, &sent);
                self.recorder.record(latency.clone());
                self.positions.insert(OpenPosition {
                    task_id: task.id,
                    mint,
                    pool,
                    dex,
                    amount: tokens,
                    signature: sent.signature.clone(),
                    opened_at: Instant::now(),
                });
                if let Some(mut reservation) = reservation {
                    reservation.signature = sent.signature.clone();
                    self.reservations.insert((task.id, mint), reservation);
                }
                CopyOutcome::Submitted {
                    task_id: task.id,
                    signature: sent.signature,
                    mint,
                    side: Side::Buy,
                    amount: tokens,
                    latency,
                    mirrored: self.mirrored(Some(intent), task, mint, spent),
                    cold_pool_fetch_ms,
                }
            }
            Err(reason) => CopyOutcome::Skipped(SkipReason::BuildFailed(reason)),
        }
    }

    /// Mirror a sell of a position this copy actually holds.
    ///
    /// The amount comes from what the engine knows it holds, never from an RPC
    /// balance read: the whole point of the ledger and the overlay is that the
    /// exit path stays zero-RPC.
    ///
    /// A task that owns its exits does not mirror the target's sell at all: its
    /// own exit rules decide when the position leaves.
    async fn sell(
        &self,
        intent: &CopySwapIntent,
        task: &TaskSnapshot,
        decode_us: u64,
        started: Instant,
    ) -> CopyOutcome {
        if task.exit_mode == ExitMode::BuyOnly {
            return CopyOutcome::Skipped(SkipReason::ExitModeDisabled);
        }
        let Some(mint) = intent.mint else {
            return CopyOutcome::Skipped(SkipReason::NothingToSell);
        };
        let Some(held) = self.held(task.id, &mint) else {
            return CopyOutcome::Skipped(SkipReason::NothingToSell);
        };
        self.exit(&held, task, mint, Some(intent), decode_us, started)
            .await
    }

    /// Sell a position back because the trade it copied did not land.
    ///
    /// This is not a mirrored sell: nothing on the target side asked for it. It
    /// runs the same zero-RPC exit path — cached blockhash, cached fee, the pool
    /// state already in memory — with the sell's larger retry budget. A position
    /// the SQLite book does not carry yet is found in the recent-buy overlay.
    pub async fn force_exit(&self, task: &TaskSnapshot, mint: Pubkey) -> CopyOutcome {
        let started = Instant::now();
        // The copy is sold back, so whatever place it held in the positions book
        // is given back whether or not the exit could be built.
        self.reservations.remove(&(task.id, mint));
        let Some(held) = self.held(task.id, &mint) else {
            return CopyOutcome::Skipped(SkipReason::NothingToSell);
        };
        self.exit(&held, task, mint, None, 0, started).await
    }

    /// Submit an exit of `held` and forget the position once it is sent.
    ///
    /// `intent` is the target's sell this exit mirrors; without one it is a
    /// rollback, whose latency is recorded without a signal to measure it from.
    async fn exit(
        &self,
        held: &Held,
        task: &TaskSnapshot,
        mint: Pubkey,
        intent: Option<&CopySwapIntent>,
        decode_us: u64,
        started: Instant,
    ) -> CopyOutcome {
        let draft = match self.draft_exit(held, task, mint).await {
            Ok(draft) => draft,
            Err(reason) => return CopyOutcome::Skipped(reason),
        };
        match self.send(draft, retry_budget(Side::Sell)).await {
            Ok(sent) => {
                let latency = match intent {
                    Some(intent) => self.submitted_latency(intent, decode_us, started, &sent),
                    None => rollback_latency(&sent.signature, &sent, started),
                };
                self.recorder.record(latency.clone());
                self.forget(task.id, &mint);
                CopyOutcome::Submitted {
                    task_id: task.id,
                    signature: sent.signature,
                    mint,
                    side: Side::Sell,
                    amount: held.amount,
                    latency,
                    mirrored: self.mirrored(intent, task, mint, 0),
                    cold_pool_fetch_ms: None,
                }
            }
            Err(reason) => CopyOutcome::Skipped(SkipReason::BuildFailed(reason)),
        }
    }

    /// What the ledger and the paper pipeline are told about the trade a copy
    /// mirrors. `intent` is the target's transaction; without one the copy is a
    /// rollback and mirrors nothing.
    fn mirrored(
        &self,
        intent: Option<&CopySwapIntent>,
        task: &TaskSnapshot,
        mint: Pubkey,
        spent: u64,
    ) -> MirroredTrade {
        let decimals = intent
            .and_then(|intent| intent.pool)
            .and_then(|pool| self.markets.get(&pool))
            .and_then(|market| market.decimals(&mint));
        MirroredTrade {
            wallet: task.wallet,
            target: intent.map(|intent| TargetTrade {
                sol: match intent.side {
                    Side::Buy => bought_sol(intent.sol_amount, task.cap_lamports),
                    Side::Sell => intent
                        .sol_amount
                        .map(|lamports| lamports as f64 / LAMPORTS_PER_SOL)
                        .unwrap_or_default(),
                },
                tokens: intent
                    .token_amount
                    .map(|raw| whole_units(raw, decimals))
                    .unwrap_or_default(),
            }),
            spent,
        }
    }

    /// Build the copy of the target's buy: the same swap on the same pool, or a
    /// route when no venue builder knows the swap.
    ///
    /// Both spend what the task's sizing rules ask for, and answer with what
    /// that is, in lamports.
    async fn draft_buy(
        &self,
        intent: &CopySwapIntent,
        task: &TaskSnapshot,
    ) -> Result<(Pubkey, Draft, u64), SkipReason> {
        let spend = task.buy_lamports(intent.sol_amount)?;
        // A hop chain through pump.fun's AMM is the target's own route: it is
        // copied as it lies, and no router is asked for a quote.
        if let Some(route) = &intent.route {
            let draft = self
                .draft_multihop(route, spend, intent.target_slot)
                .await?;
            return Ok((route.target(), draft, spend));
        }
        let native = match intent.pool {
            Some(pool) => {
                self.draft_native(pool, intent.dex, task, Side::Buy, intent.mint, spend)
                    .await
            }
            None => Err(SkipReason::NoMarket(
                "the target's swap names no pool".to_owned(),
            )),
        };
        match native {
            Ok(built) => Ok((built.0, built.1, spend)),
            // A cold pool is warm by the next delivery of the swap, which is
            // then copied the fast way. A route would arrive seconds later.
            Err(reason @ SkipReason::ColdPool(_)) => Err(reason),
            Err(reason) => {
                let mint = intent.mint.ok_or_else(|| {
                    SkipReason::NoMarket("the target's swap names no token".to_owned())
                })?;
                let request = RouteRequest {
                    side: Side::Buy,
                    mint,
                    amount: spend,
                    slippage_bps: task.slippage_bps,
                };
                let draft = self.fallback(request, intent.target_slot, reason).await?;
                Ok((mint, draft, spend))
            }
        }
    }

    /// Build an exit of `held`: through the pool it was bought from, or — when
    /// that pool cannot sell it — through the swap routers.
    ///
    /// An exit falls back on every native failure, a cold pool included: a
    /// position that cannot be exited costs money, where a late buy only costs
    /// price.
    async fn draft_exit(
        &self,
        held: &Held,
        task: &TaskSnapshot,
        mint: Pubkey,
    ) -> Result<Draft, SkipReason> {
        let native = match held.pool {
            Some(pool) => {
                self.draft_native(pool, held.dex, task, Side::Sell, Some(mint), held.amount)
                    .await
            }
            None => Err(SkipReason::NoMarket(
                "the position was bought through a router".to_owned(),
            )),
        };
        match native {
            Ok((_, draft)) => Ok(draft),
            Err(reason) => {
                let request = RouteRequest {
                    side: Side::Sell,
                    mint,
                    amount: held.amount,
                    slippage_bps: task.slippage_bps,
                };
                self.fallback(request, None, reason).await
            }
        }
    }

    /// Build the target's own swap against a cached pool, for our wallet.
    ///
    /// `spend` is what the copy puts in: the sized lamports of a buy, which
    /// leaves the token amount to the quote, or the tokens of a sell.
    async fn draft_native(
        &self,
        pool: Pubkey,
        dex: DexKind,
        task: &TaskSnapshot,
        side: Side,
        mint: Option<Pubkey>,
        spend: u64,
    ) -> Result<(Pubkey, Draft), SkipReason> {
        let (market, cold_pool_fetch_ms, cold_error) =
            self.markets.resolve_timed(&pool, MARKET_WAIT).await;
        let Some(market) = market else {
            return Err(SkipReason::ColdPool(
                cold_error.unwrap_or_else(|| "the pool is not in the cache".to_owned()),
            ));
        };
        let Some(mint) = mint.or_else(|| non_wsol_mint(market.as_ref())) else {
            return Err(SkipReason::NoMarket(
                "the pool does not name a token side".to_owned(),
            ));
        };
        let plan = self
            .plan(&market, dex, task, side, mint, spend)
            .map_err(SkipReason::NoMarket)?;
        let tokens = match side {
            Side::Buy => plan.quote.min_out,
            Side::Sell => spend,
        };
        Ok((
            mint,
            Draft::Native {
                pool,
                dex,
                tokens,
                expected_out: plan.quote.expected_out,
                cold_pool_fetch_ms,
                instructions: plan.instructions,
            },
        ))
    }

    /// Build the copy of a multi-hop buy: the target's own chain of pump.fun
    /// venues, for our wallet.
    ///
    /// The chain is the quote, so nothing is fetched for a price. Its account
    /// list is too long for a packet as static keys, so the message loads the
    /// pump.fun constants from a lookup table. A cached table costs nothing; the
    /// missing ones are read at once, and the first table that makes the copy
    /// fit a packet wins.
    async fn draft_multihop(
        &self,
        route: &MultiHopRoute,
        spend: u64,
        target_slot: Option<u64>,
    ) -> Result<Draft, SkipReason> {
        let started = Instant::now();
        let payer = self.payer.pubkey();
        let mut instructions = vec![
            ComputeBudgetInstruction::set_compute_unit_limit(MULTIHOP_COMPUTE_UNITS),
            ComputeBudgetInstruction::set_compute_unit_price(
                self.runtime.priority_fee.micro_lamports(1),
            ),
        ];
        instructions.extend(route.buy_instructions(&payer, spend));
        instructions.push(
            self.runtime
                .sender
                .tip_instruction(&payer)
                .map_err(|error| SkipReason::BuildFailed(error.to_string()))?,
        );
        let blockhash = self.cached_blockhash().map_err(SkipReason::BuildFailed)?;

        let cache = self.decoder.alt_cache();
        let keys: Vec<Pubkey> = multihop::TABLES
            .iter()
            .filter_map(|text| Pubkey::from_str(text).ok())
            .collect();
        let missing: Vec<Pubkey> = keys
            .iter()
            .filter(|key| cache.get(key).is_none())
            .copied()
            .collect();
        let mut refusal = None;
        if !missing.is_empty() {
            let fetched = tokio::time::timeout(
                TABLE_TIMEOUT,
                futures::future::join_all(missing.iter().map(|key| {
                    cache.fetch(
                        &self.runtime.client,
                        &self.runtime.rpc_url,
                        key,
                        TABLE_TIMEOUT,
                    )
                })),
            )
            .await;
            refusal = match fetched {
                Ok(results) => results.into_iter().find_map(Result::err),
                Err(_) => Some(format!(
                    "no table answered within {} ms",
                    TABLE_TIMEOUT.as_millis()
                )),
            };

            // A read is a round trip to the node: ask the kill switch again
            // with the allowance a routed copy gets.
            let live = &self.runtime.live_slots;
            let verdict = self.settings.kill_switch.check_live_with_budget(
                target_slot.unwrap_or_else(|| live.current_slot()),
                live,
                elapsed_ms(started),
                ROUTE_BUDGET_MS,
            );
            if !verdict.is_proceed() {
                return Err(SkipReason::Latency(verdict.reason().unwrap_or_default()));
            }
        }

        let tables: Vec<Arc<AddressLookupTableAccount>> = keys
            .iter()
            .filter_map(|key| cache.get(key))
            .collect();
        if tables.is_empty() {
            return Err(SkipReason::BuildFailed(format!(
                "the multi-hop lookup tables are unavailable: {}",
                refusal.unwrap_or_else(|| "none is configured".to_owned())
            )));
        }

        let mut unbuildable = None;
        for table in &tables {
            let message = crate::chains::solana::solana_sdk::message::v0::Message::try_compile(
                &payer,
                &instructions,
                std::slice::from_ref(&**table),
                blockhash,
            );
            let message = match message {
                Ok(message) => message,
                Err(error) => {
                    unbuildable = Some(error.to_string());
                    continue;
                }
            };
            let transaction = VersionedTransaction {
                signatures: vec![Signature::default()],
                message: VersionedMessage::V0(message),
            };
            let fits = bincode::serialize(&transaction)
                .is_ok_and(|wire| wire.len() <= PACKET_DATA_SIZE);
            if fits {
                return Ok(Draft::MultiHop { transaction });
            }
        }
        Err(SkipReason::BuildFailed(match unbuildable {
            Some(reason) => format!(
                "no lookup table makes the multi-hop copy fit a packet: {reason}"
            ),
            None => "no lookup table makes the multi-hop copy fit a packet".to_owned(),
        }))
    }

    /// Build the copy the native path could not, through the swap routers.
    ///
    /// Only when the configuration allows it; otherwise the native path's own
    /// reason stands.
    async fn fallback(
        &self,
        request: RouteRequest,
        target_slot: Option<u64>,
        native_reason: SkipReason,
    ) -> Result<Draft, SkipReason> {
        if !self.settings.allow_router_fallback {
            return Err(native_reason);
        }
        logger::debug(
            LogTag::Trader,
            &format!(
                "helius_copy route side={} mint={} native={native_reason:?}",
                request.side.id(),
                request.mint
            ),
        );
        self.route(request, target_slot).await
    }

    /// Price and build a swap through the swap routers and dress it as a copy.
    ///
    /// A quote and a build are two HTTP round trips, so this is not on the
    /// zero-RPC budget: it gets its own deadline, and the kill switch is asked
    /// again afterwards with that deadline as its allowance.
    async fn route(
        &self,
        request: RouteRequest,
        target_slot: Option<u64>,
    ) -> Result<Draft, SkipReason> {
        let started = Instant::now();
        let payer = self.payer.pubkey();
        let routed =
            match tokio::time::timeout(ROUTE_BUDGET, self.routes.build(&request, &payer)).await {
                Ok(Ok(routed)) => routed,
                Ok(Err(reason)) => return Err(SkipReason::RouteFailed(reason)),
                Err(_) => {
                    return Err(SkipReason::RouteFailed(format!(
                        "no swap router built the copy within {ROUTE_BUDGET_MS} ms"
                    )))
                }
            };

        // The route keeps its lookup tables: expanded to a legacy message it
        // would usually not fit a packet.
        let lookups = match &routed.transaction.message {
            VersionedMessage::V0(message) => message.address_table_lookups.as_slice(),
            VersionedMessage::Legacy(_) => &[],
        };
        let tables = if lookups.is_empty() {
            Vec::new()
        } else {
            self.decoder
                .alt_cache()
                .resolve(
                    &self.runtime.client,
                    &self.runtime.rpc_url,
                    lookups,
                    TABLE_TIMEOUT,
                )
                .await
                .map_err(|reason| {
                    SkipReason::RouteFailed(format!(
                        "the route's lookup tables are unavailable: {reason}"
                    ))
                })?
        };
        let lead = routed_lead(&self.runtime.sender, &payer).map_err(SkipReason::RouteFailed)?;
        let transaction = with_leading(
            &routed.transaction,
            &lead,
            payer,
            self.cached_blockhash().map_err(SkipReason::BuildFailed)?,
            &loaded_tables(&tables),
        )
        .map_err(SkipReason::RouteFailed)?;

        let live = &self.runtime.live_slots;
        let verdict = self.settings.kill_switch.check_live_with_budget(
            target_slot.unwrap_or_else(|| live.current_slot()),
            live,
            elapsed_ms(started),
            ROUTE_BUDGET_MS,
        );
        if !verdict.is_proceed() {
            return Err(SkipReason::Latency(verdict.reason().unwrap_or_default()));
        }

        let tokens = match request.side {
            Side::Buy => routed.min_out,
            Side::Sell => request.amount,
        };
        Ok(Draft::Routed {
            tokens,
            expected_out: routed.expected_out,
            transaction,
        })
    }

    /// Build and sign a copy, then submit it.
    async fn send(&self, draft: Draft, attempts: u8) -> Result<Sent, String> {
        let build_started = Instant::now();
        let transaction = match draft {
            Draft::Native { instructions, .. } => self
                .runtime
                .build_copy(self.payer.as_ref(), &instructions, self.cached_blockhash()?)
                .map_err(|error| error.to_string())?,
            Draft::Routed { transaction, .. } | Draft::MultiHop { transaction } => {
                // The route already carries the cached blockhash and the Sender
                // instructions; it only wants our signature. A versioned
                // transaction has no `sign`: the message is signed as it lies.
                let mut transaction = transaction;
                let message = transaction.message.serialize();
                transaction.signatures[0] = self.payer.sign_message(&message);
                transaction
            }
        };
        let build_us = build_started.elapsed().as_micros() as u64;

        let sent = Instant::now();
        let signature = self.submitter.submit(&transaction, attempts).await?;
        Ok(Sent {
            signature,
            rtt_ms: elapsed_ms(sent),
            build_us,
        })
    }

    /// What the task holds of `mint`: from this engine's ledger first, then from
    /// the recent-buy overlay.
    ///
    /// The SQLite book learns of a copy-buy seconds after it landed. Inside that
    /// window the overlay answers with the amount the buy really received, so an
    /// exit that must not wait finds the position instead of nothing.
    pub fn held(&self, task_id: i64, mint: &Pubkey) -> Option<Held> {
        if let Some(position) = self.positions.get(task_id, mint) {
            return Some(Held {
                pool: position.pool,
                dex: position.dex,
                amount: position.amount,
                signature: position.signature,
            });
        }
        self.recent.get(task_id, mint).map(|buy| Held {
            pool: buy.pool,
            dex: buy.dex,
            amount: buy.amount,
            signature: buy.signature,
        })
    }

    /// Report that our copy-buy `signature` landed and received `received` base
    /// units of `mint`.
    ///
    /// The amount replaces the quoted minimum in this engine's ledger and enters
    /// the recent-buy overlay, which every engine of this process reads: an exit
    /// in the following minute sells what was really received, whether or not
    /// the engine that submitted the buy is still the one asked to sell.
    pub fn landed(&self, task_id: i64, mint: &Pubkey, signature: &str, received: u64) {
        if received == 0 {
            return;
        }
        let (pool, dex) = match self.positions.get(task_id, mint) {
            // The ledger moved on to a later buy of the same token: this report
            // belongs to a buy that no longer counts, and its amount must not
            // reach the overlay as if it were the position's.
            Some(position) if position.signature != signature => return,
            Some(position) => (position.pool, position.dex),
            // A buy this engine did not submit was routed, or its engine is
            // gone: either way the exit finds its way through a router.
            None => (None, routed_dex()),
        };
        self.positions.refine(task_id, mint, signature, received);
        self.recent.insert(RecentBuy {
            task_id,
            mint: *mint,
            pool,
            dex,
            amount: received,
            signature: signature.to_owned(),
            landed_at: Instant::now(),
        });
    }

    /// Report that our copy-buy `signature` did not land. Nothing of it may be
    /// sold afterwards, by this engine or by another.
    pub fn abandon(&self, task_id: i64, mint: &Pubkey, signature: &str) {
        self.positions.remove_if(task_id, mint, signature);
        self.recent.remove_if(task_id, mint, signature);
        self.release_place(task_id, mint, signature);
    }

    /// Report that the chain never answered whether our copy-buy `signature`
    /// landed.
    ///
    /// The copy stays in this engine's ledgers — it may well have landed — but
    /// it can no longer be booked, so the place it held in the positions book
    /// is given back. The wallet-history sync books the tokens if they arrived.
    pub fn unconfirmed(&self, task_id: i64, mint: &Pubkey, signature: &str) {
        self.release_place(task_id, mint, signature);
    }

    /// Give back the place in the positions book that the copy-buy `signature`
    /// holds, if it is the buy that holds it.
    fn release_place(&self, task_id: i64, mint: &Pubkey, signature: &str) {
        self.reservations
            .remove_if(&(task_id, *mint), |_, reservation| {
                reservation.signature == signature
            });
    }

    /// Book a landed copy-buy of a task that owns its exits as the open round
    /// of its mint, which the exit rules then own.
    ///
    /// `Ok(None)` when no place is held for the task and token: a task that
    /// mirrors its target keeps its positions in the engine's own ledgers.
    pub async fn book(
        &self,
        landed: super::reconcile::LandedPosition,
    ) -> Result<Option<i64>, String> {
        let key = (landed.task_id, landed.mint);
        let Some((_, reservation)) = self.reservations.remove(&key) else {
            return Ok(None);
        };
        if reservation.signature != landed.signature {
            // Not the buy that holds the place: a newer buy of the same token
            // must not lose its place on an older buy's account.
            self.reservations.insert(key, reservation);
            return Err(format!(
                "landing {} is not the copy-buy in flight for this token",
                landed.signature
            ));
        }
        let bought = crate::positions::operations::LandedCopyBuy {
            task_id: landed.task_id,
            source_wallet: reservation.wallet.to_string(),
            mint: landed.mint.to_string(),
            signature: landed.signature,
            spent_lamports: reservation.spent,
            received: landed.amount,
        };
        let id = crate::positions::operations::book_landed_copy_buy(bought, reservation.book)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        // The positions book owns the round from here on.
        self.forget(landed.task_id, &landed.mint);
        Ok(Some(id))
    }

    /// Forget a position that was sold, in both ledgers.
    fn forget(&self, task_id: i64, mint: &Pubkey) {
        self.positions.remove(task_id, mint);
        self.recent.remove(task_id, mint);
    }

    /// Hand a paper task's copy to the paper pipeline.
    ///
    /// The pipeline records the copy from the target's own swap: it applies the
    /// task's sizing rules and quotes its own fill, as it does for a copy that
    /// arrives over the wallet watcher.
    async fn paper(
        &self,
        intent: &CopySwapIntent,
        task: &TaskSnapshot,
        decode_us: u64,
        started: Instant,
    ) -> CopyOutcome {
        let mint = match intent.mint {
            Some(mint) => Some(mint),
            None => match intent.pool {
                Some(pool) => self
                    .markets
                    .resolve(&pool, MARKET_WAIT)
                    .await
                    .and_then(|market| non_wsol_mint(market.as_ref())),
                None => None,
            },
        };
        let Some(mint) = mint else {
            return CopyOutcome::Skipped(SkipReason::NoMarket(
                "the target's swap names no token".to_owned(),
            ));
        };
        let decimals = intent
            .pool
            .and_then(|pool| self.markets.get(&pool))
            .and_then(|market| market.decimals(&mint));
        let target_sol = match intent.side {
            Side::Buy => bought_sol(intent.sol_amount, task.cap_lamports),
            Side::Sell => 0.0,
        };
        CopyOutcome::Paper(PaperCopy {
            task_id: task.id,
            wallet: intent.wallet,
            target_signature: Signature::from(intent.signature).to_string(),
            slot: intent
                .target_slot
                .unwrap_or_else(|| self.runtime.live_slots.current_slot()),
            mint,
            dex: intent.dex,
            side: intent.side,
            target_sol,
            target_tokens: intent
                .token_amount
                .map(|raw| whole_units(raw, decimals))
                .unwrap_or(0.0),
            latency: self.sample(intent, decode_us, started, None),
        })
    }

    /// Price and expand one copy into instructions, for our own wallet.
    ///
    /// The copy is ours: it is signed by, paid by and credited to our wallet, so
    /// our wallet is the owner of both token accounts of the swap.
    fn plan(
        &self,
        market: &Arc<dyn PoolMarket>,
        dex: DexKind,
        task: &TaskSnapshot,
        side: Side,
        mint: Pubkey,
        amount_in: u64,
    ) -> Result<SwapPlan, String> {
        if amount_in == 0 {
            return Err("the copy size is zero".to_owned());
        }
        let wsol = wsol_mint()?;
        let (input_mint, output_mint) = match side {
            Side::Buy => (wsol, mint),
            Side::Sell => (mint, wsol),
        };

        let intent = DirectSwapIntent {
            pool: market.pool(),
            owner: self.payer.pubkey(),
            input_mint,
            output_mint,
            amount_in,
            slippage_bps: task.slippage_bps,
        };
        let quote = quote_with_market(&intent, market.as_ref()).map_err(|e| e.to_string())?;
        let plan = build_plan(&intent, market.as_ref(), &quote).map_err(|e| e.to_string())?;

        // The plan carries the engine's generic budget. A copy uses the venue's
        // fixed budget instead, so the compute price can be the cached one.
        Ok(with_fixed_compute(
            plan,
            dex,
            self.runtime.priority_fee.micro_lamports(1),
        ))
    }

    fn cached_blockhash(&self) -> Result<Hash, String> {
        if !self.runtime.blockhash.is_ready() {
            return Err("the blockhash cache is still empty".to_owned());
        }
        Ok(self.runtime.blockhash.current())
    }

    fn sample(
        &self,
        intent: &CopySwapIntent,
        decode_us: u64,
        started: Instant,
        sender_rtt_ms: Option<u64>,
    ) -> LatencySample {
        LatencySample {
            source: intent.source.id(),
            signature: Signature::from(intent.signature).to_string(),
            slot: intent.target_slot,
            decode_us,
            build_sign_us: 0,
            sender_rtt_ms: sender_rtt_ms.unwrap_or_default(),
            // Read before the signal's own slot moves the clock: it says how
            // late the signal was when the copy was decided.
            slot_delta: intent.target_slot.map(|slot| {
                i64::try_from(self.runtime.live_slots.slots_behind(slot)).unwrap_or(i64::MAX)
            }),
            processing_ms: elapsed_ms(started),
            ms_since_bank_created: self.runtime.live_slots.ms_since_bank_created(),
        }
    }

    /// The latency of a submitted copy.
    fn submitted_latency(
        &self,
        intent: &CopySwapIntent,
        decode_us: u64,
        started: Instant,
        sent: &Sent,
    ) -> LatencySample {
        let mut sample = self.sample(intent, decode_us, started, Some(sent.rtt_ms));
        sample.build_sign_us = sent.build_us;
        sample
    }
}

#[cfg(test)]
impl CopyEngine {
    /// Point a fresh engine at a router double.
    pub(crate) fn with_routes(
        self: &mut Arc<Self>,
        routes: Arc<dyn RouteBuilder>,
    ) -> &mut Arc<Self> {
        Arc::get_mut(self)
            .expect("a fresh engine is not shared yet")
            .routes = routes;
        self
    }

    /// Point a fresh engine at a claim table of its own.
    pub(crate) fn with_claims(self: &mut Arc<Self>, claims: Arc<ClaimRegistry>) -> &mut Arc<Self> {
        Arc::get_mut(self)
            .expect("a fresh engine is not shared yet")
            .claims = claims;
        self
    }

    /// Point a fresh engine at an overlay of its own.
    pub(crate) fn with_recent(self: &mut Arc<Self>, recent: Arc<RecentBuys>) -> &mut Arc<Self> {
        Arc::get_mut(self)
            .expect("a fresh engine is not shared yet")
            .recent = recent;
        self
    }

    /// Point a fresh engine at a submitter double.
    pub(crate) fn with_submitter(
        self: &mut Arc<Self>,
        submitter: Arc<dyn Submitter>,
    ) -> &mut Arc<Self> {
        Arc::get_mut(self)
            .expect("a fresh engine is not shared yet")
            .submitter = submitter;
        self
    }

    /// Point a fresh engine at a pool-account reader of its own.
    pub(crate) fn with_market_reader(
        self: &mut Arc<Self>,
        reader: Arc<dyn AccountReader>,
    ) -> &mut Arc<Self> {
        Arc::get_mut(self)
            .expect("a fresh engine is not shared yet")
            .markets = Arc::new(MarketCache::with_reader(reader));
        self
    }

    /// Point a fresh engine at an on-demand pool source of its own.
    pub(crate) fn with_cold_markets(
        self: &mut Arc<Self>,
        cold: Arc<dyn ColdMarketSource>,
    ) -> &mut Arc<Self> {
        Arc::get_mut(self)
            .expect("a fresh engine is not shared yet")
            .markets = Arc::new(MarketCache::with_cold(
            Arc::new(direct::NodeAccounts),
            Some(cold),
        ));
        self
    }
}

/// What the target put into a buy, in SOL. A buy whose transaction does not
/// tell its SOL side is shown at the task's cap, so that the copy ledger and
/// the paper pipeline show one trade alike.
fn bought_sol(sol_amount: Option<u64>, cap_lamports: u64) -> f64 {
    sol_amount
        .filter(|lamports| *lamports > 0)
        .map(|lamports| lamports as f64 / LAMPORTS_PER_SOL)
        .unwrap_or_else(|| cap_lamports as f64 / LAMPORTS_PER_SOL)
}

/// Add a fixed compute budget and drop the plan's generic one.
fn with_fixed_compute(plan: SwapPlan, dex: DexKind, micro_lamports: u64) -> SwapPlan {
    SwapPlan {
        instructions: replace_compute_budget(plan.instructions, dex, micro_lamports),
        ..plan
    }
}

/// Drop whatever compute budget the venue's builder added and put the copy's own
/// fixed budget in front of the swap.
fn replace_compute_budget(
    instructions: Vec<Instruction>,
    dex: DexKind,
    micro_lamports: u64,
) -> Vec<Instruction> {
    let budget = compute_budget::id();
    let mut rest: Vec<Instruction> = instructions
        .into_iter()
        .filter(|instruction| instruction.program_id != budget)
        .collect();
    let mut headroom = vec![
        ComputeBudgetInstruction::set_compute_unit_limit(dex.compute_units()),
        ComputeBudgetInstruction::set_compute_unit_price(micro_lamports),
    ];
    headroom.append(&mut rest);
    headroom
}

/// The instructions a routed copy leads with: the Sender instructions, with the
/// compute unit limit raised to what a route through several pools needs.
///
/// The Sender instructions already carry a limit; a second one would be ignored,
/// so the first is replaced rather than added to.
fn routed_lead(sender: &HeliusSenderClient, payer: &Pubkey) -> Result<Vec<Instruction>, String> {
    let configured = sender.config().compute_unit_limit;
    let mut lead = sender
        .sender_instructions(payer)
        .map_err(|error| error.to_string())?;
    for instruction in &mut lead {
        if instruction.program_id == compute_budget::id() && instruction.data.first() == Some(&2) {
            instruction.data = ComputeBudgetInstruction::set_compute_unit_limit(
                configured.max(ROUTED_COMPUTE_UNITS),
            )
            .data;
        }
    }
    Ok(lead)
}

pub(super) fn wsol_mint() -> Result<Pubkey, String> {
    Pubkey::from_str(SOL_MINT).map_err(|_| "the wrapped-SOL mint is invalid".to_owned())
}

/// The token side of a pool, when the pool knows exactly one non-SOL mint.
fn non_wsol_mint(market: &dyn PoolMarket) -> Option<Pubkey> {
    let wsol = wsol_mint().ok()?;
    let (first, second) = market.mints();
    if first != wsol {
        Some(first)
    } else if second != wsol {
        Some(second)
    } else {
        None
    }
}

/// The latency of a rollback: there is no signal to measure it from, so it
/// starts when the exit began and names the sell it produced.
fn rollback_latency(signature: &str, sent: &Sent, started: Instant) -> LatencySample {
    LatencySample {
        source: "rollback",
        signature: signature.to_owned(),
        slot: None,
        decode_us: 0,
        build_sign_us: sent.build_us,
        sender_rtt_ms: sent.rtt_ms,
        slot_delta: None,
        processing_ms: elapsed_ms(started),
        ms_since_bank_created: None,
    }
}

/// Where a transaction stands: `processed`, `confirmed`, `finalized`, or the
/// confirmation level at which it failed. `None` while the chain does not know
/// the signature yet.
pub async fn signature_status(
    client: &reqwest::Client,
    rpc_url: &str,
    signature: &str,
) -> Result<Option<String>, String> {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "getSignatureStatuses",
        "params": [[signature], { "searchTransactionHistory": false }],
    });
    let result = rpc_call(client, rpc_url, body).await?;
    let status = result.pointer("/value/0");
    let Some(status) = status.filter(|status| !status.is_null()) else {
        return Ok(None);
    };
    // An RPC answers in camel case; the snake-case spelling is read too, so a
    // node that labels it the other way does not report every status as
    // merely processed.
    let level = status
        .get("confirmationStatus")
        .or_else(|| status.get("confirmation_status"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("processed");
    let failed = status.get("err").is_some_and(|error| !error.is_null());
    Ok(Some(if failed {
        format!("{level}:failed")
    } else {
        level.to_owned()
    }))
}

/// Poll a signature until the chain reports it, the deadline passes or the stack
/// shuts down. `None` means "not seen in time", which is not a failure: a
/// transaction the RPC has not seen may still land.
pub async fn await_landing(
    client: &reqwest::Client,
    rpc_url: &str,
    signature: &str,
    timeout: Duration,
    interval: Duration,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<String> {
    let deadline = Instant::now() + timeout;
    loop {
        if *shutdown.borrow() {
            return None;
        }
        if let Ok(Some(status)) = signature_status(client, rpc_url, signature).await {
            return Some(status);
        }
        if Instant::now() >= deadline {
            return None;
        }
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = shutdown.changed() => {}
        }
    }
}

/// The one compact line a signal's outcome is logged as. `source` names the
/// stream that delivered it, so an operator can tell a preconfirmation from a
/// reconciliation frame without turning on debug logging.
pub fn signal_log_line(source: &str, outcome: &CopyOutcome) -> String {
    match outcome {
        CopyOutcome::Submitted {
            side,
            mint,
            amount,
            signature,
            latency,
            cold_pool_fetch_ms,
            ..
        } => {
            let mut line = format!(
                "helius_copy signal source={source} outcome=submitted side={side:?} mint={mint} amount={amount} tx={signature} {}",
                latency.to_log_line()
            );
            if let Some(ms) = cold_pool_fetch_ms {
                line.push_str(&format!(" cold_pool_fetch_ms={ms}"));
            }
            line
        }
        CopyOutcome::Paper(copy) => format!(
            "helius_copy signal source={source} outcome=paper side={:?} mint={} amount={} {}",
            copy.side,
            copy.mint,
            copy.target_tokens,
            copy.latency.to_log_line()
        ),
        CopyOutcome::Skipped(reason) => {
            let mut line = format!(
                "helius_copy signal source={source} outcome=skipped reason={}",
                reason.label()
            );
            if let Some(detail) = reason.detail() {
                line.push_str(&format!(" detail={detail:?}"));
            }
            if let SkipReason::MissingTargetSize { minimum_lamports }
            | SkipReason::TargetBelowMinimum { minimum_lamports } = reason
            {
                line.push_str(&format!(" minimum_lamports={minimum_lamports}"));
            }
            if let SkipReason::EntryPremiumTooHigh { premium_bps } = reason {
                line.push_str(&format!(
                    " premium_pct={:.1}",
                    *premium_bps as f64 / 100.0
                ));
            }
            line
        }
    }
}

/// Write one decision to the log: a submitted copy, a paper copy, or the
/// reason a signal was refused, each as one line at info level.
pub fn log_outcome(source: &str, outcome: &CopyOutcome) {
    logger::info(LogTag::Trader, &signal_log_line(source, outcome));
}

/// How long one unparsed summary covers.
pub const UNPARSED_LOG_WINDOW: Duration = Duration::from_secs(10);

/// What the unparsed throttle wants written for one skip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnparsedLog {
    /// The window opened: one info line, with how many lines the window before
    /// suppressed.
    Summary {
        /// Lines the previous window suppressed.
        suppressed: u64,
        /// The detail of the line that opened the window.
        detail: Option<String>,
    },
    /// Inside a window: a debug line, dropped unless the module is traced.
    Debug(String),
}

/// Aggregates unparsed skip lines per source so a spamming target cannot
/// flood the log.
#[derive(Debug)]
pub struct UnparsedLogThrottle {
    window: Duration,
    windows: Mutex<HashMap<&'static str, UnparsedWindow>>,
}

#[derive(Debug, Clone, Copy)]
struct UnparsedWindow {
    started: Instant,
    suppressed: u64,
}

impl UnparsedLogThrottle {
    /// A throttle whose windows last `window`.
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            windows: Mutex::new(HashMap::new()),
        }
    }

    /// Note one unparsed skip and say how it should be logged.
    pub fn observe(
        &self,
        source: &'static str,
        detail: Option<&str>,
        now: Instant,
    ) -> UnparsedLog {
        let detail = detail.map(str::to_owned);
        let mut windows = self.windows.lock().unwrap_or_else(|error| error.into_inner());
        match windows.get_mut(source) {
            Some(window) if now.duration_since(window.started) < self.window => {
                window.suppressed += 1;
                UnparsedLog::Debug(detail.unwrap_or_default())
            }
            previous => {
                let suppressed = previous.map_or(0, |window| window.suppressed);
                windows.insert(
                    source,
                    UnparsedWindow {
                        started: now,
                        suppressed: 0,
                    },
                );
                UnparsedLog::Summary {
                    suppressed,
                    detail,
                }
            }
        }
    }
}

/// The detail of an unparsed skip, or `None` when the outcome is not one.
fn unparsed_detail(outcome: &CopyOutcome) -> Option<&str> {
    match outcome {
        CopyOutcome::Skipped(SkipReason::Undecodable(detail)) => Some(detail),
        _ => None,
    }
}

/// Write one decision to the log, aggregating `unparsed` skips per source so a
/// spamming target cannot flood the log: the first skip of a window opens it
/// with one info line carrying the count the window before suppressed, the
/// skips inside the window are only debug lines.
pub fn log_outcome_throttled(
    throttle: &UnparsedLogThrottle,
    source: &'static str,
    outcome: &CopyOutcome,
) {
    let Some(detail) = unparsed_detail(outcome) else {
        log_outcome(source, outcome);
        return;
    };
    match throttle.observe(source, Some(detail), Instant::now()) {
        UnparsedLog::Summary { suppressed, detail } => {
            let mut line = format!(
                "helius_copy signal source={source} outcome=skipped reason=unparsed suppressed_unparsed={suppressed}"
            );
            if let Some(detail) = detail {
                line.push_str(&format!(" detail={detail:?}"));
            }
            logger::info(LogTag::Trader, &line);
        }
        UnparsedLog::Debug(detail) => {
            logger::debug(
                LogTag::Trader,
                &format!(
                    "helius_copy signal source={source} outcome=skipped reason=unparsed detail={detail:?}"
                ),
            );
        }
    }
}

/// The engine's tests, and the rig they run it with: the landing tracker is
/// tested against the same engine, so the rig is shared inside the crate.
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::chains::solana::constants::{PUMP_FUN_AMM_PROGRAM_ID, PUMP_FUN_LEGACY_PROGRAM_ID};
    use crate::chains::solana::pools::types::ProgramKind;
    use crate::chains::solana::solana_packet::PACKET_DATA_SIZE;
    use crate::chains::solana::solana_sdk::address_lookup_table::state::AddressLookupTable;
    use crate::chains::solana::solana_sdk::address_lookup_table::AddressLookupTableAccount;
    use crate::helius::frame;
    use crate::helius::multihop::MultiHopRoute;
    use crate::chains::solana::rpc::types::TokenAccountInfo;
    use crate::chains::solana::solana_sdk::account::Account;
    use crate::chains::solana::solana_sdk::instruction::AccountMeta;
    use crate::chains::solana::solana_sdk::message::v0::Message as MessageV0;
    use crate::chains::solana::solana_sdk::transaction::Transaction;
    use crate::chains::solana::solana_system_interface::program as system_program;
    use crate::chains::solana::spl_token;
    use crate::chains::solana::swaps::direct::{
        AccountReader, DirectSwapResult, SwapAccounts, VenueQuote,
    };
    use crate::helius::claims::ClaimState;
    use crate::helius::dedupe::Stage;
    use crate::helius::frame::PreconfStatus;
    use crate::helius::router::Routed;
    use crate::helius::stream::{TokenBalance, TxMeta};

    /// `sha256("global:buy_exact_sol_in")[..8]` on the legacy pump programme.
    const PUMP_BUY_EXACT_SOL_IN: [u8; 8] = [56, 252, 116, 8, 158, 223, 205, 95];
    /// `sha256("global:buy_exact_quote_in_v3")[..8]` on the legacy pump
    /// programme (official IDL, `@pump-fun/pump-sdk` 4.3.1).
    const PUMP_BUY_EXACT_QUOTE_IN_V3: [u8; 8] =
        [0xe1, 0xf7, 0x50, 0x1e, 0xd5, 0xb3, 0x84, 0x88];
    /// `sha256("global:sell")[..8]`; identical on pump legacy and pump-swap.
    const PUMP_SELL: [u8; 8] = [51, 230, 133, 164, 1, 127, 131, 173];
    /// The programme of the market double's swap.
    const FAKE_PROGRAM: Pubkey = Pubkey::new_from_array([77u8; 32]);

    /// The slot every signal of these tests trades in, and the one the live clock
    /// shows, so that no copy is refused for being late unless a test says so.
    pub(crate) const SLOT: u64 = 42;
    /// The task every copy of these tests belongs to.
    pub(crate) const TASK: i64 = 7;
    /// What the task may spend on a buy: 0.1 SOL.
    const BUDGET: u64 = 100_000_000;
    /// The priority fee the tests' cache holds, in micro-lamports.
    const PRIORITY_FEE: u64 = 5_000;

    fn key(seed: u8) -> Pubkey {
        Pubkey::new_from_array([seed; 32])
    }

    fn wsol() -> Pubkey {
        wsol_mint().expect("wrapped SOL")
    }

    /// The process-wide config, which the swap engine reads its settings from.
    fn config() {
        crate::config::utils::CONFIG
            .get_or_init(|| std::sync::RwLock::new(crate::config::Config::default()));
    }

    // ---------------------------------------------------------------- doubles

    /// One swap the market double was asked to build.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct Built {
        input_mint: Pubkey,
        output_mint: Pubkey,
        amount_in: u64,
        min_out: u64,
    }

    /// The RPC node's double: every account it is asked for is missing, so a
    /// pool that is not already decoded stays cold and no test reaches a node.
    #[derive(Debug, Default)]
    struct MissingAccounts;

    #[async_trait]
    impl AccountReader for MissingAccounts {
        async fn read_accounts(
            &self,
            addresses: &[Pubkey],
        ) -> DirectSwapResult<Vec<Option<Account>>> {
            Ok(addresses.iter().map(|_| None).collect())
        }

        async fn token_accounts_of(
            &self,
            _owner: &Pubkey,
        ) -> DirectSwapResult<Vec<TokenAccountInfo>> {
            Ok(Vec::new())
        }
    }

    /// The on-demand pool source's double: it answers with the market double
    /// after counting the fetch, as the processed read of a brand-new curve
    /// would, or refuses as a missing account or a timeout would.
    #[derive(Debug)]
    pub(crate) struct FakeColdMarket {
        pool: Pubkey,
        mint: Pubkey,
        built: Arc<Mutex<Vec<Built>>>,
        fetches: AtomicU64,
        refuse: std::sync::atomic::AtomicBool,
    }

    impl FakeColdMarket {
        fn new(pool: Pubkey, mint: Pubkey, built: &Arc<Mutex<Vec<Built>>>) -> Self {
            Self {
                pool,
                mint,
                built: Arc::clone(built),
                fetches: AtomicU64::new(0),
                refuse: std::sync::atomic::AtomicBool::new(false),
            }
        }

        /// Refuse every fetch from now on.
        fn refusing(&self) {
            self.refuse.store(true, Ordering::Relaxed);
        }

        /// How often the pool was fetched on demand.
        fn fetches(&self) -> u64 {
            self.fetches.load(Ordering::Relaxed)
        }
    }

    #[async_trait]
    impl ColdMarketSource for FakeColdMarket {
        async fn fetch(&self, pool: &Pubkey) -> Result<Box<dyn PoolMarket>, String> {
            self.fetches.fetch_add(1, Ordering::Relaxed);
            if self.refuse.load(Ordering::Relaxed) {
                return Err(format!("the pool account {pool} could not be read"));
            }
            assert_eq!(*pool, self.pool, "the engine fetches the pool it was given");
            Ok(Box::new(FakeMarket::new(self.pool, self.mint, &self.built)))
        }
    }

    /// The swap engine's market double: a pool of `mint` and wrapped SOL at a
    /// fixed price of 100 lamports per token unit, which remembers every swap
    /// built against it.
    #[derive(Debug)]
    struct FakeMarket {
        pool: Pubkey,
        mint: Pubkey,
        built: Arc<Mutex<Vec<Built>>>,
        /// How many lamports one token unit costs.
        price: u64,
    }

    impl FakeMarket {
        fn new(pool: Pubkey, mint: Pubkey, built: &Arc<Mutex<Vec<Built>>>) -> Self {
            Self::at_price(pool, mint, built, 100)
        }

        /// The same market at another price; so high that a buy answers nothing.
        fn at_price(pool: Pubkey, mint: Pubkey, built: &Arc<Mutex<Vec<Built>>>, price: u64) -> Self {
            Self {
                pool,
                mint,
                built: Arc::clone(built),
                price,
            }
        }
    }

    impl PoolMarket for FakeMarket {
        fn program(&self) -> ProgramKind {
            ProgramKind::RaydiumCpmm
        }

        fn pool(&self) -> Pubkey {
            self.pool
        }

        fn mints(&self) -> (Pubkey, Pubkey) {
            (self.mint, wsol())
        }

        fn token_program(&self, _mint: &Pubkey) -> Option<Pubkey> {
            Some(spl_token::id())
        }

        fn decimals(&self, mint: &Pubkey) -> Option<u8> {
            Some(if *mint == wsol() { 9 } else { 6 })
        }

        fn quote(&self, input_mint: &Pubkey, amount_in: u64) -> DirectSwapResult<VenueQuote> {
            let expected_out = if *input_mint == wsol() {
                amount_in / self.price
            } else {
                amount_in.saturating_mul(self.price)
            };
            Ok(VenueQuote {
                amount_in,
                expected_out,
                lp_fee: 0,
                price_impact_pct: 0.0,
            })
        }

        fn swap_instruction(
            &self,
            accounts: &SwapAccounts,
            amount_in: u64,
            min_out: u64,
        ) -> DirectSwapResult<Instruction> {
            self.built.lock().expect("the built swaps").push(Built {
                input_mint: accounts.input_mint,
                output_mint: accounts.output_mint,
                amount_in,
                min_out,
            });
            Ok(Instruction {
                program_id: FAKE_PROGRAM,
                accounts: vec![
                    AccountMeta::new_readonly(accounts.owner, true),
                    AccountMeta::new(accounts.input_token_account, false),
                    AccountMeta::new(accounts.output_token_account, false),
                ],
                data: amount_in.to_le_bytes().to_vec(),
            })
        }

        fn compute_units(&self) -> u32 {
            100_000
        }
    }

    /// The router fallback's double: one unsigned swap around the owner, at a
    /// price the test chooses, or no route at all.
    #[derive(Debug, Default)]
    pub(crate) struct FakeRoutes {
        /// The minimum output every route promises.
        min_out: AtomicU64,
        /// Whether every router refuses the swap.
        fail: std::sync::atomic::AtomicBool,
        requests: Mutex<Vec<RouteRequest>>,
    }

    impl FakeRoutes {
        /// Promise at least `min_out` on every route from now on.
        pub(crate) fn promising(&self, min_out: u64) {
            self.min_out.store(min_out, Ordering::Relaxed);
        }

        /// Refuse every swap from now on.
        pub(crate) fn refusing(&self) {
            self.fail.store(true, Ordering::Relaxed);
        }
    }

    #[async_trait]
    impl RouteBuilder for FakeRoutes {
        async fn build(&self, request: &RouteRequest, owner: &Pubkey) -> Result<Routed, String> {
            self.requests
                .lock()
                .expect("the route requests")
                .push(*request);
            if self.fail.load(Ordering::Relaxed) {
                return Err("no router quotes this pair".to_owned());
            }
            let swap = Instruction {
                program_id: FAKE_PROGRAM,
                accounts: vec![AccountMeta::new_readonly(*owner, true)],
                data: request.amount.to_le_bytes().to_vec(),
            };
            let message =
                MessageV0::try_compile(owner, std::slice::from_ref(&swap), &[], Hash::default())
                    .map_err(|error| format!("the route does not compile: {error}"))?;
            let min_out = self.min_out.load(Ordering::Relaxed);
            Ok(Routed {
                transaction: VersionedTransaction {
                    signatures: vec![Default::default()],
                    message: VersionedMessage::V0(message),
                },
                min_out,
                // The double promises exactly what it quotes.
                expected_out: min_out,
            })
        }
    }

    /// The Sender's double: it keeps every copy it is handed and answers with
    /// the copy's own signature, or refuses everything.
    #[derive(Debug, Default)]
    pub(crate) struct CapturedSubmitter {
        transactions: Mutex<Vec<(VersionedTransaction, u8)>>,
        refuse: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl Submitter for CapturedSubmitter {
        async fn submit(
            &self,
            transaction: &VersionedTransaction,
            attempts: u8,
        ) -> Result<String, String> {
            self.transactions
                .lock()
                .expect("the submitted copies")
                .push((transaction.clone(), attempts));
            if self.refuse.load(Ordering::Relaxed) {
                return Err("the Sender endpoint refused the copy".to_owned());
            }
            Ok(transaction.signatures[0].to_string())
        }
    }

    // -------------------------------------------------------------------- rig

    #[derive(Debug, Clone, Copy)]
    pub(crate) struct Options {
        /// The task trades on paper.
        pub(crate) paper: bool,
        /// The pool of the signals is already decoded.
        pub(crate) warm: bool,
        /// The pool of the signals is fetched on demand, as the curve of a
        /// brand-new pump.fun token is.
        pub(crate) cold: bool,
        /// A swap no venue builder knows may be routed.
        pub(crate) fallback: bool,
        /// A copy is refused as soon as the live clock is one slot ahead of the
        /// signal, so a test can make a signal late.
        pub(crate) strict_clock: bool,
        /// The most a copy may pay over the target's own fill, in percent.
        /// Infinite turns the guard off, which is what the fixtures that do not
        /// test it use.
        pub(crate) max_entry_premium_pct: f64,
    }

    impl Default for Options {
        fn default() -> Self {
            Self {
                paper: false,
                warm: false,
                cold: false,
                fallback: true,
                strict_clock: false,
                max_entry_premium_pct: f64::INFINITY,
            }
        }
    }

    /// An engine over a stub runtime, with a double behind every seam.
    pub(crate) struct Rig {
        pub(crate) engine: Arc<CopyEngine>,
        options: Options,
        /// The wallet whose trades are copied.
        pub(crate) wallet: Keypair,
        pub(crate) mint: Pubkey,
        pub(crate) pool: Pubkey,
        swaps: Arc<Mutex<Vec<Built>>>,
        pub(crate) routes: Arc<FakeRoutes>,
        pub(crate) submitted: Arc<CapturedSubmitter>,
        pub(crate) claims: Arc<ClaimRegistry>,
        pub(crate) recent: Arc<RecentBuys>,
        cold: Arc<FakeColdMarket>,
    }

    impl Rig {
        pub(crate) fn new(options: Options) -> Self {
            Self::around(
                options,
                Keypair::new(),
                Pubkey::new_unique(),
                Pubkey::new_unique(),
                Arc::new(Mutex::new(Vec::new())),
            )
        }

        /// The same stack after a restart: a fresh ledger, signature table and
        /// runtime around the same task, claims, overlay, routers and Sender.
        fn restarted(&self) -> Self {
            let mut next = Self::around(
                self.options,
                Keypair::try_from(self.wallet.to_bytes().as_slice())
                    .expect("a keypair round-trips"),
                self.mint,
                self.pool,
                Arc::clone(&self.swaps),
            );
            let engine = Arc::get_mut(&mut next.engine).expect("a fresh engine is not shared yet");
            engine.claims = Arc::clone(&self.claims);
            engine.recent = Arc::clone(&self.recent);
            engine.routes = self.routes.clone();
            engine.submitter = self.submitted.clone();
            next.routes = Arc::clone(&self.routes);
            next.submitted = Arc::clone(&self.submitted);
            next.claims = Arc::clone(&self.claims);
            next.recent = Arc::clone(&self.recent);
            next
        }

        /// The instructions of a submitted copy as the program it calls, the
        /// accounts it names and its data.
        fn instructions_of(&self, index: usize) -> Vec<(Pubkey, Vec<Pubkey>, Vec<u8>)> {
            let transaction = &self.submitted()[index].0;
            let (keys, instructions) = match &transaction.message {
                VersionedMessage::Legacy(message) => (&message.account_keys, &message.instructions),
                VersionedMessage::V0(message) => (&message.account_keys, &message.instructions),
            };
            instructions
                .iter()
                .map(|instruction| {
                    (
                        keys[usize::from(instruction.program_id_index)],
                        instruction
                            .accounts
                            .iter()
                            .map(|index| keys[usize::from(*index)])
                            .collect(),
                        instruction.data.clone(),
                    )
                })
                .collect()
        }

        /// The copies the Sender was handed, with how often each was sent.
        pub(crate) fn submitted(&self) -> Vec<(VersionedTransaction, u8)> {
            self.submitted
                .transactions
                .lock()
                .expect("the submitted copies")
                .clone()
        }

        /// The swaps the routers were asked to build.
        pub(crate) fn routes(&self) -> Vec<RouteRequest> {
            self.routes
                .requests
                .lock()
                .expect("the route requests")
                .clone()
        }

        /// The swaps the market double built.
        pub(crate) fn swaps(&self) -> Vec<Built> {
            self.swaps.lock().expect("the built swaps").clone()
        }

        /// A buy the task's wallet sends over the preconfirmation stream: a legacy
        /// pump.fun swap of `lamports` for `mint`.
        fn buy_signal(&self, lamports: u64) -> CopySignal {
            self.buy_signal_of(lamports, 1_000)
        }

        /// A buy of `lamports` for at least `min_tokens`, as the target sends it.
        fn buy_signal_of(&self, lamports: u64, min_tokens: u64) -> CopySignal {
            let mut data = PUMP_BUY_EXACT_SOL_IN.to_vec();
            data.extend_from_slice(&lamports.to_le_bytes());
            data.extend_from_slice(&min_tokens.to_le_bytes());
            self.pump_signal(data)
        }

        /// A sell the task's wallet sends over the preconfirmation stream: a
        /// legacy pump.fun swap of `tokens` of `mint`.
        fn sell_signal(&self, tokens: u64) -> CopySignal {
            let mut data = PUMP_SELL.to_vec();
            data.extend_from_slice(&tokens.to_le_bytes());
            data.extend_from_slice(&0u64.to_le_bytes());
            self.pump_signal(data)
        }

        fn pump_signal(&self, data: Vec<u8>) -> CopySignal {
            let accounts = |mint: Option<Pubkey>, pool: Option<Pubkey>| {
                [
                    (None, false),                       // global
                    (None, false),                       // fee recipient
                    (mint, false),                       // mint
                    (pool, false),                       // bonding curve
                    (None, false),                       // associated bonding curve
                    (None, false),                       // user token account
                    (Some(self.wallet.pubkey()), false), // user
                    (None, true),                        // system
                    (None, true),                        // associated token program
                    (None, true),                        // token program
                    (None, false),                       // event authority
                    (None, true),                        // pump program
                    (None, true),                        // rent
                ]
                .iter()
                .enumerate()
                .map(|(index, (known, readonly))| AccountMeta {
                    pubkey: known.unwrap_or_else(|| key(u8::try_from(index).expect("13 accounts"))),
                    is_signer: false,
                    is_writable: !readonly,
                })
                .collect::<Vec<AccountMeta>>()
            };
            let instruction = Instruction {
                program_id: Pubkey::from_str(PUMP_FUN_LEGACY_PROGRAM_ID)
                    .expect("pump.fun programme id"),
                accounts: accounts(Some(self.mint), Some(self.pool)),
                data,
            };
            let transaction = Transaction::new_signed_with_payer(
                std::slice::from_ref(&instruction),
                Some(&self.wallet.pubkey()),
                &[&self.wallet],
                Hash::new_unique(),
            );
            self.wire_signal(&transaction, SignalSource::PreconfHelius)
        }

        /// The same wallet's swap as the wallet watcher delivers it: no wire
        /// data, only the token balances the transaction changed.
        fn meta_signal(&self, byte: u8, before: u64, after: u64) -> CopySignal {
            CopySignal {
                source: SignalSource::LaserStream,
                slot: None,
                tx_index: None,
                signature: [byte; 64],
                wire: Vec::new(),
                received_at: Instant::now(),
                status: None,
                meta: Some(TxMeta {
                    err: None,
                    pre_token_balances: balance(&self.wallet, self.mint, before),
                    post_token_balances: balance(&self.wallet, self.mint, after),
                }),
            }
        }

        /// A buy the wallet watcher reports: `mint` arrives in the wallet.
        pub(crate) fn meta_buy(&self, byte: u8) -> CopySignal {
            self.meta_signal(byte, 0, 5_000_000)
        }

        /// A sell the wallet watcher reports: `mint` leaves the wallet.
        pub(crate) fn meta_sell(&self, byte: u8) -> CopySignal {
            self.meta_signal(byte, 5_000_000, 0)
        }

        /// A signed transaction as the preconfirmation stream delivers it.
        fn wire_signal(&self, transaction: &Transaction, source: SignalSource) -> CopySignal {
            CopySignal {
                source,
                slot: Some(SLOT),
                tx_index: Some(0),
                signature: transaction.signatures[0]
                    .as_ref()
                    .try_into()
                    .expect("64 signature bytes"),
                wire: bincode::serialize(transaction).expect("the wire bytes"),
                received_at: Instant::now(),
                status: None,
                meta: None,
            }
        }

        /// The task's wallet buying through `buy_exact_quote_in_v3`, with the
        /// 17 accounts the official IDL names.
        fn v3_buy_transaction(&self) -> Transaction {
            let pump = Pubkey::from_str(PUMP_FUN_LEGACY_PROGRAM_ID).expect("pump.fun");
            let mut data = PUMP_BUY_EXACT_QUOTE_IN_V3.to_vec();
            data.extend_from_slice(&50_000_000u64.to_le_bytes()); // spendable quote in
            data.extend_from_slice(&1_000u64.to_le_bytes()); // min tokens out
            data.push(0); // partial_fill: None
            let instruction = Instruction {
                program_id: pump,
                accounts: vec![
                    AccountMeta::new_readonly(key(1), false), // global
                    AccountMeta::new_readonly(self.mint, false), // base mint
                    AccountMeta::new_readonly(wsol(), false), // quote mint
                    AccountMeta::new_readonly(key(3), false), // base token program
                    AccountMeta::new_readonly(key(4), false), // quote token program
                    AccountMeta::new(self.pool, false),       // bonding curve
                    AccountMeta::new(key(6), false),          // associated base bonding curve
                    AccountMeta::new(key(7), false),          // associated quote bonding curve
                    AccountMeta::new(self.wallet.pubkey(), false), // user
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
            };
            Transaction::new_signed_with_payer(
                std::slice::from_ref(&instruction),
                Some(&self.wallet.pubkey()),
                &[&self.wallet],
                Hash::new_unique(),
            )
        }

        fn around(
            options: Options,
            wallet: Keypair,
            mint: Pubkey,
            pool: Pubkey,
            swaps: Arc<Mutex<Vec<Built>>>,
        ) -> Self {
            config();
            let dedupe = Arc::new(SignatureDedupe::new(Duration::from_secs(60), 1_024));
            let runtime = Arc::new(crate::helius::HeliusRuntime::stub(Arc::clone(&dedupe)));
            runtime.blockhash.set(Hash::new_unique());
            runtime.priority_fee.set(PRIORITY_FEE);
            runtime.live_slots.observe_slot(SLOT);

            let tasks = TaskRegistry::new();
            tasks.replace(vec![TaskSnapshot {
                id: TASK,
                wallet: wallet.pubkey(),
                active: true,
                paper: options.paper,
                sizing: SizingMode::Fixed {
                    sol: BUDGET as f64 / LAMPORTS_PER_SOL,
                },
                cap_lamports: BUDGET,
                slippage_bps: DEFAULT_SLIPPAGE_BPS,
                buy_once_per_token: false,
                min_target_lamports: None,
                exit_mode: ExitMode::Mirror,
            }]);
            let decoder = TargetDecoder::new(
                super::super::decoder::AltCache::new(8),
                "http://127.0.0.1:1",
                Duration::from_millis(50),
            );
            let mut engine = CopyEngine::new(
                Arc::clone(&runtime),
                decoder,
                tasks,
                dedupe,
                Arc::new(Keypair::new()),
                EngineSettings {
                    auto_exit_on_target_fail: true,
                    allow_router_fallback: options.fallback,
                    max_entry_premium_pct: options.max_entry_premium_pct,
                    kill_switch: LatencyKillSwitch {
                        max_slot_lag: if options.strict_clock {
                            0
                        } else {
                            LatencyKillSwitch::default().max_slot_lag
                        },
                        ..LatencyKillSwitch::default()
                    },
                },
            );
            let (claims, recent) = (Arc::new(ClaimRegistry::new()), Arc::new(RecentBuys::new()));
            let (routes, submitted) = (
                Arc::new(FakeRoutes::default()),
                Arc::new(CapturedSubmitter::default()),
            );
            let cold = Arc::new(FakeColdMarket::new(pool, mint, &swaps));
            if options.cold {
                let source: Arc<dyn ColdMarketSource> = cold.clone();
                engine.with_cold_markets(source);
            } else {
                engine.with_market_reader(Arc::new(MissingAccounts));
            }
            let engine = Arc::clone(
                engine
                    .with_claims(Arc::clone(&claims))
                    .with_recent(Arc::clone(&recent))
                    .with_routes(routes.clone())
                    .with_submitter(submitted.clone()),
            );
            if options.warm {
                engine
                    .markets
                    .insert(Box::new(FakeMarket::new(pool, mint, &swaps)));
            }
            Self {
                engine,
                options,
                wallet,
                mint,
                pool,
                swaps,
                routes,
                submitted,
                claims,
                recent,
                cold,
            }
        }
    }

    /// The transaction the `degen_lotus` target sent at 2026-12-06 12:33:08: a
    /// buy through Axiom's router programme, 29 accounts, tag `0x00`, the SOL
    /// amount in and the token minimum out.
    fn axiom_buy_transaction(
        wallet: &Keypair,
        mint: Pubkey,
        sol: u64,
        min_tokens: u64,
    ) -> Transaction {
        let wsol = wsol();
        let pump = Pubkey::from_str(PUMP_FUN_LEGACY_PROGRAM_ID).expect("pump.fun");
        let axiom = Pubkey::from_str(crate::chains::solana::constants::AXIOM_ROUTER_PROGRAM_ID)
            .expect("Axiom's router");
        let mut accounts: Vec<AccountMeta> = (0..29)
            .map(|index| {
                AccountMeta::new(
                    Pubkey::new_from_array([u8::try_from(index + 1).expect("29 accounts"); 32]),
                    false,
                )
            })
            .collect();
        accounts[0] = AccountMeta::new(wallet.pubkey(), true);
        accounts[1] = AccountMeta::new(wallet.pubkey(), false);
        accounts[3] = AccountMeta::new_readonly(system_program::id(), false);
        accounts[5] = AccountMeta::new_readonly(pump, false);
        accounts[6] = AccountMeta::new_readonly(mint, false);
        accounts[7] = AccountMeta::new_readonly(wsol, false);
        accounts[8] = AccountMeta::new_readonly(spl_token_2022::id(), false);
        accounts[9] = AccountMeta::new_readonly(spl_token::id(), false);
        // The bonding curve derived from the mint: the token still trades on
        // pump.fun's curve, so the copy is built natively against it.
        accounts[10] = AccountMeta::new(
            crate::chains::solana::swaps::direct::venues::pumpfun_legacy::bonding_curve_address(
                &mint,
            ),
            false,
        );
        accounts[13] = AccountMeta::new(wallet.pubkey(), false);
        accounts[19] = AccountMeta::new_readonly(system_program::id(), false);
        accounts[21] = AccountMeta::new_readonly(pump, false);
        let mut data = vec![0x00];
        data.extend_from_slice(&sol.to_le_bytes());
        data.extend_from_slice(&min_tokens.to_le_bytes());
        data.extend_from_slice(&[0x00, 0x01, 0x34, 0x82, 0x3c]);
        let swap = Instruction {
            program_id: axiom,
            accounts,
            data,
        };
        Transaction::new_signed_with_payer(
            std::slice::from_ref(&swap),
            Some(&wallet.pubkey()),
            &[wallet],
            Hash::new_unique(),
        )
    }

    /// One token balance of `wallet`, or none.
    fn balance(wallet: &Keypair, mint: Pubkey, amount: u64) -> Vec<TokenBalance> {
        if amount == 0 {
            return Vec::new();
        }
        vec![TokenBalance {
            mint: mint.to_string(),
            owner: Some(wallet.pubkey().to_string()),
            amount,
        }]
    }

    /// What a submitted copy reports.
    #[derive(Debug)]
    pub(crate) struct Reported {
        pub(crate) side: Side,
        pub(crate) amount: u64,
        pub(crate) signature: String,
        pub(crate) latency: LatencySample,
    }

    pub(crate) fn reported(outcome: &CopyOutcome) -> Reported {
        let CopyOutcome::Submitted {
            side,
            amount,
            signature,
            latency,
            ..
        } = outcome
        else {
            panic!("expected a submitted copy, got {outcome:?}")
        };
        Reported {
            side: *side,
            amount: *amount,
            signature: signature.clone(),
            latency: latency.clone(),
        }
    }

    fn skipped(outcome: &CopyOutcome) -> &SkipReason {
        let CopyOutcome::Skipped(reason) = outcome else {
            panic!("expected a skipped copy, got {outcome:?}")
        };
        reason
    }

    /// The one instruction of a submitted copy that calls `program`, if any.
    fn calling(rig: &Rig, index: usize, program: Pubkey) -> Option<(Pubkey, Vec<Pubkey>, Vec<u8>)> {
        rig.instructions_of(index)
            .into_iter()
            .find(|(called, _, _)| *called == program)
    }

    fn budget_instructions(rig: &Rig, index: usize) -> Vec<Vec<u8>> {
        rig.instructions_of(index)
            .into_iter()
            .filter(|(program, _, _)| *program == compute_budget::id())
            .map(|(_, _, data)| data)
            .collect()
    }

    // ------------------------------------------------------------ pure rules

    #[test]
    fn sol_amounts_convert_to_lamports() {
        assert_eq!(sol_to_lamports(0.1), 100_000_000);
        assert_eq!(sol_to_lamports(1.0), 1_000_000_000);
        assert_eq!(sol_to_lamports(0.000_000_001), 1);
        assert_eq!(sol_to_lamports(0.0), 0);
        assert_eq!(sol_to_lamports(-0.5), 0);
        assert_eq!(sol_to_lamports(f64::NAN), 0);
        assert_eq!(sol_to_lamports(f64::INFINITY), 0);
    }

    #[test]
    fn slippage_percentages_convert_to_basis_points() {
        assert_eq!(pct_to_bps(1.0), 100);
        assert_eq!(pct_to_bps(0.5), 50);
        assert_eq!(pct_to_bps(150.0), 10_000, "capped at 100 %");
        assert_eq!(pct_to_bps(0.001), 1, "floored at one basis point");
        assert_eq!(pct_to_bps(0.0), DEFAULT_SLIPPAGE_BPS);
        assert_eq!(pct_to_bps(-1.0), DEFAULT_SLIPPAGE_BPS);
        assert_eq!(pct_to_bps(f64::NAN), DEFAULT_SLIPPAGE_BPS);
    }

    #[test]
    fn only_a_speculative_copy_is_rolled_back() {
        let exit = |source, failed, confirmed| rollback_decision(source, true, failed, confirmed);
        for source in [
            SignalSource::PreconfHelius,
            SignalSource::PreconfBam,
            SignalSource::Preprocessed,
        ] {
            assert_eq!(
                exit(source, true, true),
                RollbackDecision::Exit,
                "{source:?}: the target failed"
            );
            assert_eq!(
                exit(source, false, false),
                RollbackDecision::Exit,
                "{source:?}: the target never landed"
            );
            assert_eq!(exit(source, false, true), RollbackDecision::Keep);
        }
        assert_eq!(
            exit(SignalSource::LaserStream, true, false),
            RollbackDecision::Keep,
            "a swap the target already landed is never rolled back"
        );
        assert_eq!(
            rollback_decision(SignalSource::PreconfHelius, false, true, false),
            RollbackDecision::Keep,
            "the task did not ask for it"
        );
    }

    #[test]
    fn a_sell_gets_more_attempts_than_a_buy() {
        assert_eq!(retry_budget(Side::Buy), 2);
        assert_eq!(retry_budget(Side::Sell), 3);
    }

    // --------------------------------------------------------- the task set

    /// A live task that sizes every copy with `sizing`.
    fn snapshot(id: i64, wallet: Pubkey, active: bool, budget: u64) -> TaskSnapshot {
        let mut task = sized(
            id,
            wallet,
            SizingMode::Fixed {
                sol: budget as f64 / LAMPORTS_PER_SOL,
            },
            budget,
        );
        task.active = active;
        task
    }

    /// A live task of `wallet` that sizes its copies with `sizing` and may spend
    /// `cap` lamports on one.
    fn sized(id: i64, wallet: Pubkey, sizing: SizingMode, cap: u64) -> TaskSnapshot {
        TaskSnapshot {
            id,
            wallet,
            active: true,
            paper: false,
            sizing,
            cap_lamports: cap,
            slippage_bps: DEFAULT_SLIPPAGE_BPS,
            buy_once_per_token: false,
            min_target_lamports: None,
            exit_mode: ExitMode::Mirror,
        }
    }

    /// A live task as the store holds it, reduced the way the task registry
    /// reduces it: a fixed size of `budget` lamports and the given exit mode.
    fn stored(
        id: i64,
        wallet: Pubkey,
        budget: u64,
        exit_mode: crate::trader::copy::ExitMode,
    ) -> TaskSnapshot {
        let sol = budget as f64 / LAMPORTS_PER_SOL;
        let task = crate::trader::copy::CopyTask {
            id,
            chain: crate::chains::ChainId::Solana,
            target_address: wallet.to_string(),
            label: None,
            enabled: true,
            mode: TradingMode::Live,
            sizing: crate::trader::copy::SizingMode::Fixed { sol },
            exit_mode,
            exit_policy_overrides: Default::default(),
            max_native_per_trade: sol,
            max_native_per_token: 1.0,
            total_budget_native: 5.0,
            min_target_trade_native: None,
            max_target_trade_native: None,
            buy_once_per_token: false,
            slippage_pct: f64::from(DEFAULT_SLIPPAGE_BPS) / 100.0,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            require_filter_pass: None,
            copy_stable_quoted: None,
            pause_reason: None,
            paused_at: None,
            paper_started_at: None,
        };
        TaskSnapshot::from_task(&task).expect("a valid address is a task")
    }

    #[test]
    fn a_task_is_found_by_its_wallet() {
        let (alice, bob) = (Pubkey::new_unique(), Pubkey::new_unique());
        let tasks = TaskRegistry::new();
        assert_eq!(tasks.revision(), 0);
        assert!(tasks.find(&alice).is_none(), "an empty set matches nothing");

        tasks.replace(vec![
            snapshot(1, alice, true, 1_000_000),
            snapshot(2, alice, true, 2_000_000),
            snapshot(3, bob, false, 1_000_000),
            snapshot(4, bob, true, 0),
        ]);
        assert_eq!(tasks.revision(), 1);
        assert_eq!(tasks.find(&alice).map(|task| task.id), Some(1));
        assert!(
            tasks.find(&bob).is_none(),
            "a paused task and a task without a budget do not copy"
        );
        assert_eq!(
            tasks.wallets(),
            vec![alice, bob],
            "every active wallet is watched, each once"
        );
    }

    #[test]
    fn a_task_is_reduced_to_what_the_hot_path_reads() {
        let wallet = Keypair::new();
        let mut task = crate::trader::copy::CopyTask {
            id: 11,
            chain: crate::chains::ChainId::Solana,
            target_address: wallet.pubkey().to_string(),
            label: Some("a label the hot path never reads".to_owned()),
            enabled: true,
            mode: TradingMode::Paper,
            sizing: crate::trader::copy::SizingMode::Fixed { sol: 0.25 },
            exit_mode: crate::trader::copy::ExitMode::Mirror,
            exit_policy_overrides: Default::default(),
            max_native_per_trade: 0.25,
            max_native_per_token: 1.0,
            total_budget_native: 5.0,
            min_target_trade_native: None,
            max_target_trade_native: None,
            buy_once_per_token: true,
            slippage_pct: 2.5,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            require_filter_pass: None,
            copy_stable_quoted: None,
            pause_reason: None,
            paused_at: None,
            paper_started_at: None,
        };
        let reduced = TaskSnapshot::from_task(&task).expect("a valid address is a task");
        assert_eq!(reduced.id, 11);
        assert_eq!(reduced.wallet, wallet.pubkey());
        assert!(reduced.active && reduced.paper && reduced.buy_once_per_token);
        assert_eq!(reduced.sizing, SizingMode::Fixed { sol: 0.25 });
        assert_eq!(reduced.cap_lamports, 250_000_000);
        assert_eq!(reduced.slippage_bps, 250);
        assert!(reduced.is_runnable());

        task.mode = TradingMode::Live;
        task.pause_reason = Some(crate::trader::copy::CopyPauseReason::User);
        let paused = TaskSnapshot::from_task(&task).expect("still a task");
        assert!(!paused.active && !paused.paper);

        task.target_address = "not an address".to_owned();
        assert!(TaskSnapshot::from_task(&task).is_none());
    }

    #[test]
    fn a_tasks_target_minimum_reaches_the_hot_path() {
        let wallet = Keypair::new();
        let mut task = crate::trader::copy::CopyTask {
            id: 12,
            chain: crate::chains::ChainId::Solana,
            target_address: wallet.pubkey().to_string(),
            label: None,
            enabled: true,
            mode: TradingMode::Live,
            sizing: crate::trader::copy::SizingMode::Fixed { sol: 0.05 },
            exit_mode: crate::trader::copy::ExitMode::Mirror,
            exit_policy_overrides: Default::default(),
            max_native_per_trade: 0.05,
            max_native_per_token: 1.0,
            total_budget_native: 5.0,
            min_target_trade_native: Some(1.0),
            max_target_trade_native: None,
            buy_once_per_token: true,
            slippage_pct: 2.5,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            require_filter_pass: None,
            copy_stable_quoted: None,
            pause_reason: None,
            paused_at: None,
            paper_started_at: None,
        };
        let minimum = |task: &crate::trader::copy::CopyTask| {
            TaskSnapshot::from_task(task)
                .expect("a valid address is a task")
                .min_target_lamports
        };
        assert_eq!(minimum(&task), Some(1_000_000_000), "1 SOL");
        task.min_target_trade_native = Some(0.05);
        assert_eq!(minimum(&task), Some(50_000_000), "0.05 SOL");
        task.min_target_trade_native = None;
        assert_eq!(minimum(&task), None, "no minimum: every size is copied");
    }

    // ------------------------------------------------------------ the ledger

    #[test]
    fn positions_are_keyed_by_task_and_mint() {
        let (mint, other) = (Pubkey::new_unique(), Pubkey::new_unique());
        let positions = OpenPositions::new();
        let position = |task_id: i64, mint: Pubkey, signature: &str, amount: u64| OpenPosition {
            task_id,
            mint,
            pool: None,
            dex: DexKind::Router,
            amount,
            signature: signature.to_owned(),
            opened_at: Instant::now(),
        };
        assert!(positions.is_empty());
        positions.insert(position(1, mint, "a", 10));
        positions.insert(position(1, other, "b", 20));
        positions.insert(position(2, mint, "c", 30));
        assert_eq!(positions.len(), 3);
        assert_eq!(
            positions
                .get(1, &mint)
                .map(|held| (held.signature, held.amount)),
            Some(("a".to_owned(), 10))
        );

        // A report names the buy it belongs to.
        assert!(!positions.remove_if(1, &mint, "another-buy"));
        positions.refine(1, &mint, "another-buy", 99);
        assert_eq!(positions.get(1, &mint).map(|held| held.amount), Some(10));
        positions.refine(1, &mint, "a", 99);
        positions.refine(1, &mint, "a", 0);
        assert_eq!(
            positions.get(1, &mint).map(|held| held.amount),
            Some(99),
            "what was received replaces the minimum; a zero report is no fill"
        );

        assert!(positions.remove_if(1, &mint, "a"));
        assert!(positions.get(1, &mint).is_none());
        assert_eq!(positions.get(2, &mint).map(|held| held.amount), Some(30));
        assert_eq!(positions.all().len(), 2);
        assert!(positions.remove(2, &mint).is_some());
        assert!(positions.remove(2, &mint).is_none());
    }

    // ------------------------------------------------------ the native copy

    #[tokio::test]
    async fn a_native_copy_is_built_for_our_wallet() {
        let rig = Rig::new(Options {
            warm: true,
            ..Options::default()
        });
        let signal = rig.buy_signal(50_000_000);
        let outcome = rig.engine.handle(signal.clone()).await;
        let reported = reported(&outcome);
        assert_eq!(reported.side, Side::Buy);

        let submitted = rig.submitted();
        assert_eq!(submitted.len(), 1);
        let (transaction, attempts) = &submitted[0];
        assert_eq!(*attempts, 2, "a buy is sent at most twice");
        let payer = rig.engine.payer.pubkey();
        let VersionedMessage::Legacy(message) = &transaction.message else {
            panic!("a native copy is a legacy transaction")
        };
        assert_eq!(
            message.header.num_required_signatures, 1,
            "our wallet is the only signer"
        );
        assert_eq!(message.account_keys[0], payer, "our wallet pays the fee");
        assert!(
            !message.account_keys.contains(&rig.wallet.pubkey()),
            "the copied wallet signs nothing"
        );
        assert!(
            transaction.signatures[0].verify(payer.as_ref(), &transaction.message.serialize()),
            "the copy is signed by our wallet"
        );
        assert_eq!(
            message.recent_blockhash,
            rig.engine.runtime.blockhash.current(),
            "signed against the cached blockhash"
        );

        // The same swap on the same pool, for our own token accounts.
        let swap = calling(&rig, 0, FAKE_PROGRAM).expect("the venue's swap");
        assert_eq!(swap.1[0], payer, "the swap runs for our wallet");
        let ata_of = |mint: &Pubkey| {
            crate::chains::solana::spl_associated_token_account::get_associated_token_address(
                &payer, mint,
            )
        };
        assert!(
            swap.1.contains(&ata_of(&rig.mint)) && swap.1.contains(&ata_of(&wsol())),
            "our wallet's token accounts are swapped: {:?}",
            swap.1
        );

        let built = rig.swaps();
        assert_eq!(built.len(), 1);
        assert_eq!(
            (built[0].input_mint, built[0].output_mint),
            (wsol(), rig.mint)
        );
        assert!(
            built[0].amount_in > 0 && built[0].amount_in <= BUDGET,
            "the copy spends the task's budget: {}",
            built[0].amount_in
        );
        assert!(
            built[0].min_out > 0 && built[0].min_out < built[0].amount_in / 100,
            "the position is recorded with the slippage-adjusted minimum"
        );
        assert_eq!(reported.amount, built[0].min_out);

        let position = rig
            .engine
            .positions
            .get(TASK, &rig.mint)
            .expect("the buy is recorded");
        assert_eq!(position.pool, Some(rig.pool));
        assert_eq!(position.dex, DexKind::PumpFunLegacy);
        assert_eq!(position.amount, built[0].min_out);
        assert_eq!(position.signature, reported.signature);
        assert_eq!(
            rig.claims.state(TASK, signal.signature),
            Some(ClaimState::Complete),
            "the wallet watcher finds the swap copied"
        );
    }

    #[tokio::test]
    async fn the_copy_budget_replaces_the_sender_budget() {
        let rig = Rig::new(Options {
            warm: true,
            ..Options::default()
        });
        // What the Sender asks for on its own, and what the copy must carry
        // instead: on-chain only the first limit and the first price count.
        let sender = rig.engine.runtime.sender.config();
        assert_ne!(
            (
                u64::from(sender.compute_unit_limit),
                sender.compute_unit_price
            ),
            (
                u64::from(DexKind::PumpFunLegacy.compute_units()),
                PRIORITY_FEE
            ),
            "the test needs a Sender budget that differs from the copy's"
        );

        let outcome = rig.engine.handle(rig.buy_signal(50_000_000)).await;
        assert!(matches!(outcome, CopyOutcome::Submitted { .. }));

        let budget = budget_instructions(&rig, 0);
        assert_eq!(
            budget,
            vec![
                ComputeBudgetInstruction::set_compute_unit_limit(
                    DexKind::PumpFunLegacy.compute_units()
                )
                .data,
                ComputeBudgetInstruction::set_compute_unit_price(PRIORITY_FEE).data,
            ],
            "one compute-unit limit and one price: the venue's budget at the cached fee"
        );
        let instructions = rig.instructions_of(0);
        assert_eq!(instructions[0].0, compute_budget::id(), "the budget leads");
        assert_eq!(instructions[1].0, compute_budget::id());
        // Then the tip to Sender, out of our wallet.
        let tip = &instructions[2];
        assert_eq!(
            tip.0,
            crate::chains::solana::solana_system_interface::program::id()
        );
        assert_eq!(tip.1[0], rig.engine.payer.pubkey());
        assert_eq!(tip.2[0], 2, "a system transfer");
        let lamports = u64::from_le_bytes(tip.2[4..12].try_into().expect("eight bytes"));
        assert_eq!(lamports, super::super::sender::DEFAULT_TIP_LAMPORTS);
    }

    /// A transaction as one stream delivers it, with the success proof that
    /// stream carries.
    fn delivery(
        transaction: &Transaction,
        source: SignalSource,
        status: Option<PreconfStatus>,
        meta: Option<TxMeta>,
    ) -> CopySignal {
        CopySignal {
            source,
            slot: Some(SLOT),
            tx_index: Some(0),
            signature: transaction.signatures[0]
                .as_ref()
                .try_into()
                .expect("64 signature bytes"),
            wire: bincode::serialize(transaction).expect("the wire bytes"),
            received_at: Instant::now(),
            status,
            meta,
        }
    }

    /// A `buy_exact_quote_in_v3` whose leader execution succeeded
    /// (`preconf_helius`, status 1) is decoded natively and copied.
    #[tokio::test]
    async fn a_v3_buy_from_a_successful_preconfirmation_is_built_and_submitted() {
        let rig = Rig::new(Options {
            warm: true,
            ..Options::default()
        });
        let transaction = rig.v3_buy_transaction();
        let signal = delivery(
            &transaction,
            SignalSource::PreconfHelius,
            Some(PreconfStatus::HeliusSuccess),
            None,
        );

        let outcome = rig.engine.handle(signal.clone()).await;
        let reported = reported(&outcome);
        assert_eq!(reported.side, Side::Buy);
        assert!(rig.engine.dedupe.is_claimed(signal.signature));

        let built = rig.swaps();
        assert_eq!(built.len(), 1, "the native pump builder built the copy");
        assert_eq!(built[0].output_mint, rig.mint);
    }

    /// The same v3 buy on the status-less `preprocessed` stream is refused
    /// without a claim, so the later LaserStream delivery with a null `err`
    /// still copies it.
    #[tokio::test]
    async fn a_statusless_v3_buy_stays_unclaimed_for_the_laserstream_delivery() {
        let rig = Rig::new(Options {
            warm: true,
            ..Options::default()
        });
        let transaction = rig.v3_buy_transaction();
        let first = delivery(&transaction, SignalSource::Preprocessed, None, None);
        // The stream records the sighting before the consumer sees it.
        rig.engine.dedupe.record_attempt(first.signature);

        let outcome = rig.engine.handle(first.clone()).await;
        assert!(matches!(skipped(&outcome), SkipReason::Undecodable(_)));
        assert_eq!(
            rig.engine.dedupe.stage(first.signature),
            Some(Stage::Attempted),
            "the status-less delivery must not claim the signature"
        );
        assert!(rig.submitted().is_empty());

        let second = delivery(
            &transaction,
            SignalSource::LaserStream,
            None,
            Some(TxMeta {
                err: None,
                pre_token_balances: vec![],
                post_token_balances: vec![],
            }),
        );
        assert_eq!(second.signature, first.signature);

        let outcome = rig.engine.handle(second).await;
        let reported = reported(&outcome);
        assert_eq!(reported.side, Side::Buy);
        assert!(rig.engine.dedupe.is_claimed(first.signature));
        assert_eq!(rig.swaps().len(), 1);
    }

    /// Unparsed skips are summarized once per window; the lines inside the
    /// window stay at debug level and carry the count of the window before.
    #[test]
    fn unparsed_skips_are_summarized_once_per_window() {
        let throttle = UnparsedLogThrottle::new(Duration::from_secs(10));
        let start = Instant::now();
        let detail = "no swap instruction of a known venue";

        assert_eq!(
            throttle.observe("preprocessed", Some(detail), start),
            UnparsedLog::Summary {
                suppressed: 0,
                detail: Some(detail.to_owned()),
            }
        );
        for step in 1..=5 {
            assert_eq!(
                throttle.observe(
                    "preprocessed",
                    Some(detail),
                    start + Duration::from_millis(step * 100),
                ),
                UnparsedLog::Debug(detail.to_owned())
            );
        }
        assert_eq!(
            throttle.observe(
                "preprocessed",
                Some("another reason"),
                start + Duration::from_secs(10),
            ),
            UnparsedLog::Summary {
                suppressed: 5,
                detail: Some("another reason".to_owned()),
            }
        );
    }

    /// Every source keeps its own window, so a spammy preprocessed stream
    /// cannot hide the LaserStream skips.
    #[test]
    fn every_source_gets_its_own_unparsed_window() {
        let throttle = UnparsedLogThrottle::new(Duration::from_secs(10));
        let start = Instant::now();
        assert!(matches!(
            throttle.observe("preprocessed", Some("a"), start),
            UnparsedLog::Summary { .. }
        ));
        assert!(matches!(
            throttle.observe("laserstream_ws", Some("b"), start),
            UnparsedLog::Summary { .. }
        ));
        assert_eq!(
            throttle.observe("preprocessed", Some("a"), start + Duration::from_millis(1)),
            UnparsedLog::Debug("a".to_owned())
        );
    }

    /// Only `unparsed` goes through the throttle; every other skip keeps its
    /// own info line.
    #[test]
    fn only_unparsed_skips_are_throttled() {
        assert_eq!(
            unparsed_detail(&CopyOutcome::Skipped(SkipReason::Undecodable("x".to_owned()))),
            Some("x")
        );
        assert_eq!(
            unparsed_detail(&CopyOutcome::Skipped(SkipReason::TargetBelowMinimum {
                minimum_lamports: 1,
            })),
            None
        );
        assert_eq!(
            unparsed_detail(&CopyOutcome::Skipped(SkipReason::Latency("late".to_owned()))),
            None
        );
    }

    #[tokio::test]
    async fn a_cold_pool_is_not_routed_on_a_buy() {
        let rig = Rig::new(Options::default());
        let outcome = rig.engine.handle(rig.buy_signal(50_000_000)).await;
        assert!(
            matches!(skipped(&outcome), SkipReason::ColdPool(_)),
            "{outcome:?}"
        );
        assert!(rig.submitted().is_empty());
        assert!(rig.routes().is_empty(), "a cold pool is warmed, not routed");

        // The next delivery finds the pool decoded and is copied the fast way.
        rig.engine
            .markets
            .insert(Box::new(FakeMarket::new(rig.pool, rig.mint, &rig.swaps)));
        let outcome = rig.engine.handle(rig.buy_signal(50_000_000)).await;
        assert_eq!(reported(&outcome).side, Side::Buy);
        assert!(rig.routes().is_empty());
    }

    #[tokio::test]
    async fn a_cold_pool_is_fetched_on_demand_and_the_copy_is_built_natively() {
        let rig = Rig::new(Options {
            cold: true,
            ..Options::default()
        });
        let outcome = rig.engine.handle(rig.buy_signal(50_000_000)).await;
        let CopyOutcome::Submitted {
            side,
            cold_pool_fetch_ms,
            ..
        } = &outcome
        else {
            panic!("expected a submitted copy, got {outcome:?}");
        };
        assert_eq!(*side, Side::Buy);
        assert!(
            cold_pool_fetch_ms.is_some(),
            "the on-demand fetch's latency is reported: {outcome:?}"
        );
        assert_eq!(rig.cold.fetches(), 1, "one on-demand read of the pool");
        assert!(rig.routes().is_empty(), "no Jupiter quote on the fast path");
        assert_eq!(rig.swaps().len(), 1, "the copy was built natively");
        assert_eq!(rig.submitted().len(), 1);
        assert!(
            signal_log_line("preconf_helius", &outcome).contains("cold_pool_fetch_ms="),
            "the signal line carries the fetch latency"
        );

        // The pool is decoded now: the next signal of the same curve pays no
        // fetch and still goes out natively.
        let outcome = rig.engine.handle(rig.buy_signal(50_000_000)).await;
        let CopyOutcome::Submitted {
            cold_pool_fetch_ms, ..
        } = &outcome
        else {
            panic!("expected a second submitted copy, got {outcome:?}");
        };
        assert_eq!(*cold_pool_fetch_ms, None, "the warm pool is reused");
        assert_eq!(rig.cold.fetches(), 1, "no second read of the same pool");
    }

    #[tokio::test]
    async fn a_pool_the_on_demand_fetch_cannot_produce_stays_cold() {
        let rig = Rig::new(Options {
            cold: true,
            ..Options::default()
        });
        rig.cold.refusing();
        let outcome = rig.engine.handle(rig.buy_signal(50_000_000)).await;
        assert!(
            matches!(skipped(&outcome), SkipReason::ColdPool(_)),
            "{outcome:?}"
        );
        assert_eq!(rig.cold.fetches(), 1);
        assert!(rig.routes().is_empty(), "a cold pool is warmed, not routed");
        assert!(rig.submitted().is_empty());
    }

    #[tokio::test]
    async fn a_pool_that_stays_cold_says_why_in_the_signal_line() {
        let rig = Rig::new(Options {
            cold: true,
            ..Options::default()
        });
        rig.cold.refusing();
        let outcome = rig.engine.handle(rig.buy_signal(50_000_000)).await;
        let line = signal_log_line("preconf_helius", &outcome);
        assert!(line.contains("reason=cold_pool"), "{line}");
        assert!(
            line.contains("could not be read"),
            "the signal line says why the pool stayed cold: {line}"
        );
    }

    // ---------------------------------------------------------- cold fetch

    /// The pump.fun legacy programme, as the venue registry knows it.
    fn pump_legacy() -> Pubkey {
        Pubkey::from_str(PUMP_FUN_LEGACY_PROGRAM_ID).expect("pump.fun")
    }

    /// Pump's separate fee programme, which owns the tier table.
    fn pump_fee_program() -> Pubkey {
        Pubkey::from_str("pfeeUxB6jkeY1Hxd7CsFCAjcbHA9rWtchMGdZ6VojVZ").expect("pump fee programme")
    }

    /// The `Global` account the legacy venue derives.
    fn global_address() -> Pubkey {
        Pubkey::find_program_address(&[b"global"], &pump_legacy()).0
    }

    /// The `FeeConfig` account the legacy venue derives.
    fn fee_config_address() -> Pubkey {
        Pubkey::find_program_address(&[b"fee_config", pump_legacy().as_ref()], &pump_fee_program())
            .0
    }

    /// A brand-new pump.fun token as the chain holds it: the curve account
    /// (which names no mint), the token account the curve owns, the mint, and
    /// pump's two configuration accounts.
    struct NewToken {
        pool: Pubkey,
        mint: Pubkey,
        accounts: HashMap<Pubkey, Account>,
        owned: Vec<TokenAccountInfo>,
    }

    fn new_token() -> NewToken {
        let mint = Pubkey::new_unique();
        let pool = Pubkey::new_unique();
        let account = |owner: Pubkey, data: Vec<u8>| Account {
            lamports: 1_000_000,
            data,
            owner,
            ..Account::default()
        };

        // A curve of a token that was just created: the full virtual reserves,
        // nothing sold yet, and the default quote mint of a native-SOL curve.
        let mut curve = vec![0u8; 150];
        curve[0..8].copy_from_slice(&[0x17, 0xb7, 0xf8, 0x37, 0x60, 0xd8, 0xac, 0x60]);
        curve[8..16].copy_from_slice(&1_073_000_000_000_000u64.to_le_bytes());
        curve[16..24].copy_from_slice(&30_000_000_000u64.to_le_bytes());
        curve[24..32].copy_from_slice(&793_100_000_000_000u64.to_le_bytes());
        curve[40..48].copy_from_slice(&1_000_000_000_000_000u64.to_le_bytes());
        curve[49..81].copy_from_slice(Pubkey::new_unique().as_ref());

        // The base mint layout both token programmes share: decimals at 44.
        let mut mint_data = vec![0u8; 82];
        mint_data[44] = 6;

        // Global: one protocol fee recipient and two distinct buyback ones.
        let mut global = vec![0u8; 741 + 8 * 32];
        global[162..194].copy_from_slice(Pubkey::new_unique().as_ref());
        global[741..773].copy_from_slice(Pubkey::new_unique().as_ref());
        global[773..805].copy_from_slice(Pubkey::new_unique().as_ref());

        // FeeConfig: discriminator, bump, admin, three flat rates, then one
        // tier of a u128 threshold and the same three rates.
        let mut fee_config = vec![0u8; 65 + 4 + 40];
        fee_config[65..69].copy_from_slice(&1u32.to_le_bytes());
        fee_config[85..93].copy_from_slice(&20u64.to_le_bytes());
        fee_config[93..101].copy_from_slice(&30u64.to_le_bytes());
        fee_config[101..109].copy_from_slice(&30u64.to_le_bytes());

        NewToken {
            pool,
            mint,
            accounts: HashMap::from([
                (pool, account(pump_legacy(), curve)),
                (
                    mint,
                    account(crate::chains::solana::spl_token_2022::id(), mint_data),
                ),
                (global_address(), account(pump_legacy(), global)),
                (fee_config_address(), account(pump_fee_program(), fee_config)),
            ]),
            owned: vec![TokenAccountInfo {
                account: Pubkey::new_unique().to_string(),
                mint: mint.to_string(),
                balance: 793_100_000_000_000,
                decimals: 6,
                is_token_2022: true,
                is_nft: false,
                is_frozen: false,
                lamports: 2_039_280,
            }],
        }
    }

    /// What a cold fetch asked its node for.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum ColdRead {
        Account(Pubkey),
        Accounts(Vec<Pubkey>),
        TokenAccounts(Pubkey),
    }

    /// A cold node's double: it answers from a table of accounts and records
    /// every read.
    struct FakeColdNode {
        accounts: HashMap<Pubkey, Account>,
        owned: Result<Vec<TokenAccountInfo>, String>,
        reads: Mutex<Vec<ColdRead>>,
        /// The curve read and the token-account read wait for each other, so a
        /// fetch that reads them one after the other is never answered.
        together: Option<Arc<tokio::sync::Barrier>>,
        /// The token-account read never answers.
        silent: bool,
    }

    impl FakeColdNode {
        /// A node that holds `token`, answering each read on its own.
        fn of(token: &NewToken) -> Self {
            Self {
                accounts: token.accounts.clone(),
                owned: Ok(token.owned.clone()),
                reads: Mutex::new(Vec::new()),
                together: None,
                silent: false,
            }
        }

        /// The same node, on which the two first reads only complete together.
        fn together(token: &NewToken) -> Self {
            Self {
                together: Some(Arc::new(tokio::sync::Barrier::new(2))),
                ..Self::of(token)
            }
        }

        /// The same node, whose token-account read never answers.
        fn silent(token: &NewToken) -> Self {
            Self {
                silent: true,
                ..Self::of(token)
            }
        }

        fn reads(&self) -> Vec<ColdRead> {
            self.reads.lock().expect("the recorded reads").clone()
        }
    }

    #[async_trait]
    impl ColdNode for FakeColdNode {
        async fn account(&self, address: &Pubkey) -> Result<Option<Account>, String> {
            self.reads
                .lock()
                .expect("the recorded reads")
                .push(ColdRead::Account(*address));
            if let Some(together) = &self.together {
                together.wait().await;
            }
            Ok(self.accounts.get(address).cloned())
        }

        async fn accounts(&self, addresses: &[Pubkey]) -> Result<Vec<Option<Account>>, String> {
            self.reads
                .lock()
                .expect("the recorded reads")
                .push(ColdRead::Accounts(addresses.to_vec()));
            Ok(addresses
                .iter()
                .map(|address| self.accounts.get(address).cloned())
                .collect())
        }

        async fn token_accounts(&self, owner: &Pubkey) -> Result<Vec<TokenAccountInfo>, String> {
            self.reads
                .lock()
                .expect("the recorded reads")
                .push(ColdRead::TokenAccounts(*owner));
            if self.silent {
                return std::future::pending().await;
            }
            if let Some(together) = &self.together {
                together.wait().await;
            }
            self.owned.clone()
        }
    }

    /// Why the fetch of `pool` through `node` stayed cold.
    async fn cold_error(node: FakeColdNode, pool: &Pubkey) -> String {
        NodeColdMarkets::with_node(Arc::new(node))
            .fetch(pool)
            .await
            .err()
            .expect("the pool stays cold")
    }

    #[tokio::test(start_paused = true)]
    async fn a_cold_fetch_reads_the_curve_and_its_token_account_together() {
        config();
        let token = new_token();
        let node = Arc::new(FakeColdNode::together(&token));
        let market = NodeColdMarkets::with_node(node.clone())
            .fetch(&token.pool)
            .await
            .expect("the new curve decodes");
        assert_eq!(market.program(), ProgramKind::PumpFunLegacy);
        assert_eq!(market.pool(), token.pool);
        assert!(
            market.trades(&wsol(), &token.mint),
            "the decoded market is the new token's curve"
        );
        assert_eq!(
            node.reads(),
            vec![
                ColdRead::Account(token.pool),
                ColdRead::TokenAccounts(token.pool),
                ColdRead::Accounts(vec![token.mint, global_address(), fee_config_address()]),
            ],
            "every account came through the cold node, and the curve was read once"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_cold_fetch_that_is_not_answered_in_time_is_refused() {
        config();
        let token = new_token();
        let started = tokio::time::Instant::now();
        let error = cold_error(FakeColdNode::silent(&token), &token.pool).await;
        assert!(
            error.contains(&format!(
                "the cold fetch of {} was not answered within {} ms",
                token.pool,
                COLD_FETCH_TIMEOUT.as_millis()
            )),
            "{error}"
        );
        assert_eq!(
            started.elapsed(),
            COLD_FETCH_TIMEOUT,
            "the whole fetch is bounded, not just one of its reads"
        );
    }

    #[tokio::test]
    async fn a_cold_fetch_says_why_the_pool_stayed_cold() {
        config();
        let token = new_token();

        // The curve is not on chain (yet).
        let mut missing_curve = FakeColdNode::of(&token);
        missing_curve.accounts.remove(&token.pool);
        let error = cold_error(missing_curve, &token.pool).await;
        assert!(error.contains("does not exist"), "{error}");

        // The curve's token account cannot be read.
        let rate_limited = FakeColdNode {
            owned: Err("the node is rate limited".to_owned()),
            ..FakeColdNode::of(&token)
        };
        let error = cold_error(rate_limited, &token.pool).await;
        assert!(error.contains("the node is rate limited"), "{error}");

        // The mint is not visible at this commitment.
        let mut missing_mint = FakeColdNode::of(&token);
        missing_mint.accounts.remove(&token.mint);
        let error = cold_error(missing_mint, &token.pool).await;
        assert!(error.contains("account does not exist"), "{error}");
    }

    // ------------------------------------------------------- entry premium

    /// A warm rig whose task copies at most `max_entry_premium_pct` over the
    /// target's own fill.
    fn premium_rig(max_entry_premium_pct: f64) -> Rig {
        Rig::new(Options {
            warm: true,
            max_entry_premium_pct,
            ..Options::default()
        })
    }

    #[test]
    fn the_default_entry_premium_is_fifteen_percent() {
        assert_eq!(EngineSettings::default().max_entry_premium_pct, 15.0);
    }

    #[test]
    fn the_entry_premium_is_measured_against_the_targets_own_fill() {
        // Our 0.1 SOL for 995,000 units against the target's 0.05 SOL for
        // 625,000: 25.62 % over its price.
        assert_eq!(
            entry_premium_bps(Some(50_000_000), Some(625_000), 100_000_000, 995_000),
            Some(2_562)
        );
        // The same copy against a target fill of 560,000: 12.56 % over.
        assert_eq!(
            entry_premium_bps(Some(50_000_000), Some(560_000), 100_000_000, 995_000),
            Some(1_256)
        );
        // The same copy against a target that paid 125 lamports a token (0.05 SOL
        // for 400,000): our fill is below its price, so there is no premium.
        assert_eq!(
            entry_premium_bps(Some(50_000_000), Some(400_000), 100_000_000, 995_000),
            None,
            "a fill below the target's price is no premium"
        );
        assert_eq!(
            entry_premium_bps(None, Some(625_000), 100_000_000, 995_000),
            None,
            "without the target's size there is nothing to compare"
        );
        assert_eq!(
            entry_premium_bps(Some(50_000_000), None, 100_000_000, 995_000),
            None,
            "without the target's fill there is nothing to compare"
        );
        assert_eq!(
            entry_premium_bps(Some(50_000_000), Some(625_000), 100_000_000, 0),
            None,
            "a quote without output cannot be compared"
        );
    }

    #[tokio::test]
    async fn an_entry_over_the_premium_is_skipped_and_the_watcher_stands_down() {
        let rig = premium_rig(15.0);
        let signal = rig.buy_signal_of(50_000_000, 625_000);
        let outcome = rig.engine.handle(signal.clone()).await;
        assert_eq!(
            skipped(&outcome),
            &SkipReason::EntryPremiumTooHigh {
                premium_bps: 2_562
            }
        );
        assert!(rig.submitted().is_empty(), "no buy at 25 % over the target");
        assert!(rig.routes().is_empty());
        let line = signal_log_line("preconf_helius", &outcome);
        assert!(
            line.contains("reason=entry_premium_too_high") && line.contains("premium_pct=25.6"),
            "{line}"
        );
        assert_eq!(
            rig.claims.state(TASK, signal.signature),
            Some(ClaimState::Complete),
            "the claim blocks the wallet watcher"
        );

        // The watcher's own delivery of the same swap finds the claim taken and
        // does not execute the too-expensive buy after all.
        let mut watcher = rig.meta_buy(9);
        watcher.signature = signal.signature;
        let outcome = rig.engine.handle(watcher).await;
        assert_eq!(skipped(&outcome), &SkipReason::CopiedElsewhere);
        assert!(rig.submitted().is_empty());
    }

    #[tokio::test]
    async fn an_entry_within_the_premium_is_copied() {
        let rig = premium_rig(15.0);
        let outcome = rig.engine.handle(rig.buy_signal_of(50_000_000, 560_000)).await;
        assert_eq!(reported(&outcome).side, Side::Buy);
        assert_eq!(rig.submitted().len(), 1);
    }

    /// A buy whose entry cannot be compared with the target's own fill is not
    /// sent at all while a premium is configured. A swap delivered as balance
    /// changes alone names no SOL amount, and a copy of it would pay whatever
    /// the pool asks.
    #[tokio::test]
    async fn a_buy_without_the_targets_own_fill_is_not_sent_unmeasured() {
        let rig = premium_rig(15.0);
        rig.routes.promising(950_000);
        let signal = rig.meta_buy(3);
        let outcome = rig.engine.handle(signal.clone()).await;
        assert!(
            matches!(skipped(&outcome), SkipReason::UnmeasuredEntry(_)),
            "nothing bounds what this copy pays: {outcome:?}"
        );
        assert!(rig.submitted().is_empty());
        assert!(
            rig.routes().is_empty(),
            "no quote is spent on a buy that cannot be measured"
        );
        assert_eq!(
            rig.claims.state(TASK, signal.signature),
            None,
            "the wallet watcher may still copy it"
        );
        let line = signal_log_line("laserstream_ws", &outcome);
        assert!(line.contains("reason=unmeasured_entry"), "{line}");
    }

    /// The same buy with the premium switched off is copied as before.
    #[tokio::test]
    async fn an_unmeasured_buy_is_routed_when_no_premium_is_configured() {
        let rig = Rig::new(Options::default());
        rig.routes.promising(950_000);
        let outcome = rig.engine.handle(rig.meta_buy(3)).await;
        assert_eq!(reported(&outcome).side, Side::Buy);
        assert_eq!(rig.submitted().len(), 1);
    }

    /// A quote that answers no tokens leaves the copy without a floor: the
    /// premium cannot be measured and the swap would fill at any price.
    #[tokio::test]
    async fn a_buy_whose_quote_answers_nothing_is_not_sent_unmeasured() {
        let rig = premium_rig(15.0);
        rig.engine.markets.insert(Box::new(FakeMarket::at_price(
            rig.pool,
            rig.mint,
            &rig.swaps,
            u64::MAX,
        )));
        rig.routes.promising(0);
        let outcome = rig
            .engine
            .handle(rig.buy_signal_of(50_000_000, 625_000))
            .await;
        assert!(
            matches!(skipped(&outcome), SkipReason::UnmeasuredEntry(_)),
            "a buy without a floor is not sent: {outcome:?}"
        );
        assert!(rig.submitted().is_empty());
    }

    // ------------------------------------------------------- multi-hop copies

    /// What pump.fun's AMM answers to its `multi_hop_swap` instruction.
    const MULTI_HOP_SWAP: [u8; 8] = [0x2b, 0x64, 0x49, 0x13, 0xe9, 0xf6, 0x6f, 0x94];
    /// The accounts the target's router puts in front of the AMM's own block.
    const MULTI_HOP_LEAD: usize = 6;
    /// The accounts pump.fun's AMM names in front of the hops of a route.
    const MULTI_HOP_FIXED: usize = 16;
    /// The accounts the router appends behind the hops.
    const MULTI_HOP_TRAILER: usize = 9;

    /// The real multi-hop buys of the DEV wallets (2026-12-08 and 2026-12-09):
    /// Solana transaction v1 wires whose Axiom route walks three or four
    /// pump.fun venues into a token.
    fn multihop_buys() -> [&'static [u8]; 3] {
        [
            include_bytes!("../../tests/fixtures/helius/axiom-multihop-v1-buy-1.bin"),
            include_bytes!("../../tests/fixtures/helius/axiom-multihop-v1-buy-2.bin"),
            include_bytes!("../../tests/fixtures/helius/axiom-multihop-v1-buy-3.bin"),
        ]
    }

    /// The fee payer of a wire, which is the wallet that trades.
    fn trader_of(wire: &[u8]) -> Pubkey {
        frame::decode_wire(wire)
            .expect("the v1 wire decodes")
            .message
            .static_account_keys()
            .first()
            .copied()
            .expect("a transaction has a fee payer")
    }

    /// The accounts of the router's swap instruction in a real wire: the second
    /// top-level instruction, behind the router's own fee instruction.
    fn traders_swap_accounts(wire: &[u8]) -> Vec<Pubkey> {
        let transaction = frame::decode_wire(wire).expect("the v1 wire decodes");
        let VersionedMessage::Legacy(message) = transaction.message else {
            panic!("a v1 wire is presented as a legacy message");
        };
        let swap = message.instructions.get(1).expect("the swap instruction");
        swap.accounts
            .iter()
            .map(|index| message.account_keys[usize::from(*index)])
            .collect()
    }

    /// The `index`th lookup table the multi-hop copy path may use.
    fn table_key(index: usize) -> Pubkey {
        Pubkey::from_str(crate::helius::multihop::TABLES[index]).expect("a table key")
    }

    /// The public table of pump.fun's constants, as it is on chain, under `key`.
    fn pump_constants_table(key: Pubkey) -> AddressLookupTableAccount {
        let table = AddressLookupTable::deserialize(include_bytes!(
            "../../tests/fixtures/helius/lookup-table-gn3d.bin"
        ))
        .expect("the table account decodes");
        assert_eq!(table.meta.deactivation_slot, u64::MAX, "an active table");
        AddressLookupTableAccount {
            key,
            addresses: table.addresses.to_vec(),
        }
    }

    /// A table that holds nothing a copy names.
    fn unrelated_table(key: Pubkey) -> AddressLookupTableAccount {
        AddressLookupTableAccount {
            key,
            addresses: (0..32).map(|_| Pubkey::new_unique()).collect(),
        }
    }

    /// A rig whose task copies the wallet of `wire`, with `tables` already in
    /// the cache the copy path reads and no node behind it.
    fn multihop_rig(
        wire: &[u8],
        max_entry_premium_pct: f64,
        tables: Vec<AddressLookupTableAccount>,
    ) -> Rig {
        let rig = Rig::new(Options {
            max_entry_premium_pct,
            ..Options::default()
        });
        rig.engine
            .tasks
            .replace(vec![snapshot(TASK, trader_of(wire), true, BUDGET)]);
        for table in tables {
            rig.engine.decoder.alt_cache().insert(table);
        }
        rig
    }

    /// A real wire as a stream delivers a transaction that landed: the wire
    /// itself, the slot it is in, and the null `err` of its meta.
    fn landed_wire(wire: &[u8], byte: u8) -> CopySignal {
        CopySignal {
            source: SignalSource::LaserStream,
            slot: Some(SLOT),
            tx_index: Some(0),
            signature: [byte; 64],
            wire: wire.to_vec(),
            received_at: Instant::now(),
            status: None,
            meta: Some(TxMeta {
                err: None,
                pre_token_balances: Vec::new(),
                post_token_balances: Vec::new(),
            }),
        }
    }

    /// The instructions of a copy built around a lookup table, with every
    /// account resolved through that table.
    fn table_instructions(
        transaction: &VersionedTransaction,
        table: &AddressLookupTableAccount,
    ) -> Vec<(Pubkey, Vec<Pubkey>, Vec<u8>)> {
        let VersionedMessage::V0(message) = &transaction.message else {
            panic!("a copy that names a lookup table is a v0 message");
        };
        assert_eq!(message.address_table_lookups.len(), 1, "one table is enough");
        let lookup = &message.address_table_lookups[0];
        assert_eq!(lookup.account_key, table.key);
        let mut keys = message.account_keys.clone();
        for index in lookup
            .writable_indexes
            .iter()
            .chain(&lookup.readonly_indexes)
        {
            keys.push(table.addresses[usize::from(*index)]);
        }
        message
            .instructions
            .iter()
            .map(|instruction| {
                (
                    keys[usize::from(instruction.program_id_index)],
                    instruction
                        .accounts
                        .iter()
                        .map(|index| keys[usize::from(*index)])
                        .collect(),
                    instruction.data.clone(),
                )
            })
            .collect()
    }

    /// A multi-hop buy no aggregator can quote is copied through pump.fun's
    /// AMM itself: our own accounts, the target's venues in the target's order,
    /// what the task sizes, and the Sender's tip.
    #[tokio::test]
    async fn a_multi_hop_buy_is_copied_through_the_amms_own_swap() {
        let wire = multihop_buys()[0];
        let rig = multihop_rig(wire, f64::INFINITY, vec![pump_constants_table(table_key(0))]);
        let payer = rig.engine.payer.pubkey();
        let wsol_account = MultiHopRoute::wsol_account(&payer);
        let traders = traders_swap_accounts(wire);
        let hops =
            &traders[MULTI_HOP_LEAD + MULTI_HOP_FIXED..traders.len() - MULTI_HOP_TRAILER];
        let mint = hops[hops.len() - 5];
        let output_account =
            crate::chains::solana::spl_associated_token_account::get_associated_token_address_with_program_id(
                &payer,
                &mint,
                &spl_token_2022::id(),
            );

        let outcome = rig.engine.handle(landed_wire(wire, 1)).await;
        let reported = reported(&outcome);
        assert_eq!(reported.side, Side::Buy);
        assert_eq!(
            reported.amount, 0,
            "no quote says how many tokens the copy receives"
        );
        assert_eq!(rig.submitted().len(), 1);
        assert!(rig.routes().is_empty(), "no router is asked for a quote");
        assert!(rig.swaps().is_empty(), "no single venue builds it");

        let instructions = table_instructions(&rig.submitted()[0].0, &pump_constants_table(table_key(0)));
        assert_eq!(instructions.len(), 8, "{instructions:?}");
        assert_eq!(instructions[0].0, compute_budget::id());
        assert_eq!(
            instructions[0].2,
            ComputeBudgetInstruction::set_compute_unit_limit(400_000).data
        );
        assert_eq!(instructions[1].0, compute_budget::id());
        assert_eq!(
            instructions[1].2,
            ComputeBudgetInstruction::set_compute_unit_price(PRIORITY_FEE).data
        );

        let ata = crate::chains::solana::spl_associated_token_account::ID;
        assert_eq!(instructions[2].0, ata);
        assert_eq!(
            instructions[2].1,
            vec![
                payer,
                wsol_account,
                payer,
                wsol(),
                system_program::id(),
                spl_token::id()
            ]
        );
        assert_eq!(instructions[2].2, vec![1], "created if missing");
        assert_eq!(instructions[3].0, ata);
        assert_eq!(
            instructions[3].1,
            vec![
                payer,
                output_account,
                payer,
                mint,
                system_program::id(),
                spl_token_2022::id()
            ]
        );
        assert_eq!(instructions[3].2, vec![1], "created if missing");

        let mut wrap = vec![2, 0, 0, 0];
        wrap.extend_from_slice(&BUDGET.to_le_bytes());
        assert_eq!(instructions[4].0, system_program::id());
        assert_eq!(instructions[4].1, vec![payer, wsol_account]);
        assert_eq!(instructions[4].2, wrap);
        assert_eq!(instructions[5].0, spl_token::id());
        assert_eq!(instructions[5].1, vec![wsol_account]);
        assert_eq!(instructions[5].2, vec![17], "the wrapped balance is synced");

        let (amm, accounts, data) = &instructions[6];
        assert_eq!(
            *amm,
            Pubkey::from_str(PUMP_FUN_AMM_PROGRAM_ID).expect("pump.fun's AMM")
        );
        assert_eq!(accounts[0], payer);
        assert_eq!(accounts[1], wsol_account);
        assert_eq!(accounts[2], output_account);
        assert_eq!(
            accounts.len(),
            traders.len() - MULTI_HOP_LEAD - MULTI_HOP_TRAILER,
            "the AMM takes 16 accounts and five per hop; the target's router adds six before and nine after them"
        );
        assert_eq!(
            accounts[3..5],
            traders[MULTI_HOP_LEAD + 3..MULTI_HOP_LEAD + 5],
            "the AMM's global config and fee config"
        );
        assert_eq!(
            accounts[5],
            crate::helius::multihop::user_volume_accumulator(&payer),
            "the volume accumulator is ours, not the target's"
        );
        assert_eq!(
            &accounts[6..],
            &traders[MULTI_HOP_LEAD + 6..traders.len() - MULTI_HOP_TRAILER],
            "the AMM's own accounts and the target's venues, in order"
        );
        let mut swap = MULTI_HOP_SWAP.to_vec();
        swap.extend_from_slice(&BUDGET.to_le_bytes());
        swap.extend_from_slice(&1u64.to_le_bytes());
        assert_eq!(
            data, &swap,
            "what the task sizes, and no floor but one unit"
        );

        assert_eq!(instructions[7].0, system_program::id());
        assert_eq!(instructions[7].1[0], payer);
        assert_eq!(instructions[7].2[0], 2, "a system transfer");
        assert_eq!(
            u64::from_le_bytes(instructions[7].2[4..12].try_into().expect("eight bytes")),
            super::super::sender::DEFAULT_TIP_LAMPORTS
        );

        let held = rig.engine.held(TASK, &mint).expect("the copy is held");
        assert_eq!(held.pool, None, "no single pool mirrors a chain");
        assert_eq!(held.dex, DexKind::Axiom);
        assert_eq!(held.amount, 0);
    }

    /// Every real route fits a packet through the table, and the copy carries
    /// our own signature and the cached blockhash.
    #[tokio::test]
    async fn a_multi_hop_copy_is_signed_and_fits_a_packet() {
        for (index, wire) in multihop_buys().into_iter().enumerate() {
            let rig = multihop_rig(wire, f64::INFINITY, vec![pump_constants_table(table_key(0))]);
            let outcome = rig.engine.handle(landed_wire(wire, index as u8 + 1)).await;
            assert_eq!(reported(&outcome).side, Side::Buy, "buy {index}");

            let (transaction, _) = rig
                .submitted()
                .into_iter()
                .next()
                .expect("a submitted copy");
            let bytes = bincode::serialize(&transaction).expect("the wire bytes");
            let hop_count = (traders_swap_accounts(wire).len()
                - MULTI_HOP_LEAD
                - MULTI_HOP_FIXED
                - MULTI_HOP_TRAILER)
                / 5;
            assert!(
                bytes.len() <= PACKET_DATA_SIZE,
                "{hop_count} hops took {} bytes",
                bytes.len()
            );

            let VersionedMessage::V0(message) = &transaction.message else {
                panic!("a copy that names a lookup table is a v0 message");
            };
            assert_eq!(message.address_table_lookups.len(), 1);
            assert_eq!(message.address_table_lookups[0].account_key, table_key(0));
            assert_eq!(
                message.recent_blockhash,
                rig.engine.runtime.blockhash.current()
            );
            assert_eq!(
                transaction.verify_with_results(),
                vec![true],
                "our signature, and only ours"
            );
        }
    }

    /// A table that holds nothing the copy names leaves the message too long
    /// for a packet: the next table is tried, and the copy names that one.
    #[tokio::test]
    async fn a_multi_hop_copy_passes_over_a_table_that_does_not_make_it_fit() {
        let wire = multihop_buys()[0];
        let rig = multihop_rig(
            wire,
            f64::INFINITY,
            vec![
                unrelated_table(table_key(0)),
                pump_constants_table(table_key(1)),
            ],
        );
        let outcome = rig.engine.handle(landed_wire(wire, 1)).await;
        assert_eq!(reported(&outcome).side, Side::Buy);

        let (transaction, _) = rig
            .submitted()
            .into_iter()
            .next()
            .expect("a submitted copy");
        let instructions = table_instructions(&transaction, &pump_constants_table(table_key(1)));
        assert_eq!(instructions.len(), 8);
    }

    /// Without a table that makes the copy fit, nothing is sent, and the swap
    /// is handed back so that a later delivery may still copy it.
    #[tokio::test]
    async fn a_multi_hop_copy_is_refused_when_no_table_makes_it_fit() {
        let wire = multihop_buys()[0];
        let rig = multihop_rig(wire, f64::INFINITY, vec![unrelated_table(table_key(0))]);
        let signal = landed_wire(wire, 1);

        let outcome = rig.engine.handle(signal.clone()).await;
        let SkipReason::BuildFailed(reason) = skipped(&outcome) else {
            panic!("expected a refused build, got {outcome:?}")
        };
        assert!(reason.contains("fit a packet"), "{reason}");
        assert!(rig.submitted().is_empty());
        assert!(rig.routes().is_empty(), "a chain is never routed");
        assert_eq!(
            rig.claims.state(TASK, signal.signature),
            None,
            "a later delivery may still copy it"
        );
    }

    /// The first copy after a restart has no table in its cache: with no node
    /// to read them from, the copy is refused rather than sent oversized.
    #[tokio::test]
    async fn a_multi_hop_copy_is_refused_when_no_table_is_available() {
        let wire = multihop_buys()[0];
        let rig = multihop_rig(wire, f64::INFINITY, Vec::new());

        let outcome = rig.engine.handle(landed_wire(wire, 1)).await;
        let SkipReason::BuildFailed(reason) = skipped(&outcome) else {
            panic!("expected a refused build, got {outcome:?}")
        };
        assert!(reason.contains("lookup tables are unavailable"), "{reason}");
        assert!(rig.submitted().is_empty());
    }

    /// The DEV wallets' buys carry no token amount, and no quote exists for
    /// their route: the entry guard has nothing to measure, and the buy is
    /// copied all the same.
    #[tokio::test]
    async fn a_multi_hop_buy_is_copied_with_the_entry_guard_on() {
        for (index, wire) in multihop_buys().into_iter().enumerate() {
            let rig = multihop_rig(wire, 15.0, vec![pump_constants_table(table_key(0))]);
            let outcome = rig.engine.handle(landed_wire(wire, index as u8 + 1)).await;
            assert_eq!(reported(&outcome).side, Side::Buy, "buy {index}");
            assert_eq!(rig.submitted().len(), 1);
        }
    }

    /// The same route in the other direction is the target's sell: it is no
    /// copy, and it takes no claim.
    #[tokio::test]
    async fn a_multi_hop_sell_is_not_copied() {
        let wire = include_bytes!("../../tests/fixtures/helius/axiom-multihop-v1-sell-1.bin");
        let rig = multihop_rig(wire, f64::INFINITY, vec![pump_constants_table(table_key(0))]);
        let signal = landed_wire(wire, 1);

        let outcome = rig.engine.handle(signal.clone()).await;
        assert!(
            matches!(skipped(&outcome), SkipReason::Undecodable(_)),
            "{outcome:?}"
        );
        assert!(rig.submitted().is_empty());
        assert_eq!(rig.claims.state(TASK, signal.signature), None);
    }

    // ------------------------------------------------------- copy sizing

    /// A warm rig whose task sizes with `sizing` and may spend 0.5 SOL on a copy.
    fn sizing_rig(sizing: SizingMode) -> Rig {
        let rig = Rig::new(Options {
            warm: true,
            ..Options::default()
        });
        let wallet = rig.wallet.pubkey();
        rig.engine
            .tasks
            .replace(vec![sized(TASK, wallet, sizing, 500_000_000)]);
        rig
    }

    #[tokio::test]
    async fn a_fixed_size_below_the_cap_is_the_size_that_is_bought() {
        let rig = sizing_rig(SizingMode::Fixed { sol: 0.05 });
        let outcome = rig.engine.handle(rig.buy_signal(2_000_000_000)).await;
        assert!(
            matches!(outcome, CopyOutcome::Submitted { side: Side::Buy, .. }),
            "the copy is sent: {outcome:?}"
        );
        // The swap gets the 0.05 SOL less the platform fee taken from its input;
        // the cap of 0.5 SOL plays no part.
        assert_eq!(rig.swaps()[0].amount_in, 49_750_000);
    }

    #[tokio::test]
    async fn a_submitted_copy_carries_what_it_spent_and_what_the_target_traded() {
        let rig = sizing_rig(SizingMode::Fixed { sol: 0.05 });
        let outcome = rig.engine.handle(rig.buy_signal(2_000_000_000)).await;
        let CopyOutcome::Submitted { mirrored, .. } = &outcome else {
            panic!("the copy is sent: {outcome:?}")
        };
        assert_eq!(mirrored.wallet, rig.wallet.pubkey());
        // What the live ledger books: the task's size, with the cap left out.
        assert_eq!(mirrored.spent, 50_000_000);
        assert_eq!(
            mirrored.target.map(|trade| trade.sol),
            Some(2.0),
            "the target's own trade"
        );
    }

    #[tokio::test]
    async fn a_copy_of_a_buy_whose_size_is_unknown_is_shown_at_the_cap() {
        // The wallet watcher reports a buy by the token that arrived, not by
        // what it cost. The ledger shows such a trade at the task's cap, as the
        // paper pipeline does.
        let rig = sizing_rig(SizingMode::Fixed { sol: 0.05 });
        rig.routes.promising(1_000);
        let outcome = rig.engine.handle(rig.meta_buy(3)).await;
        let CopyOutcome::Submitted { mirrored, .. } = &outcome else {
            panic!("the copy is sent: {outcome:?}")
        };
        assert_eq!(mirrored.target.map(|trade| trade.sol), Some(0.5));
        assert_eq!(mirrored.spent, 50_000_000, "the copy itself is sized by the task");
    }

    #[test]
    fn a_copy_is_sized_by_the_task_and_only_capped_by_the_per_trade_limit() {
        let task = |sizing, cap| sized(1, Pubkey::new_unique(), sizing, cap);
        let fixed = task(SizingMode::Fixed { sol: 0.05 }, 500_000_000);
        // 0.05 SOL fixed under a 0.5 SOL cap: exactly 0.05 SOL, whatever the
        // target spent, and never the cap.
        for target in [1u64, 50_000_000, 2_000_000_000, u64::MAX] {
            assert_eq!(fixed.buy_lamports(Some(target)), Ok(50_000_000));
        }
        assert_eq!(fixed.buy_lamports(None), Ok(50_000_000), "a fixed size needs nothing from the target's trade");

        // A fixed size above the cap buys the cap.
        let capped = task(SizingMode::Fixed { sol: 0.8 }, 500_000_000);
        assert_eq!(capped.buy_lamports(Some(2_000_000_000)), Ok(500_000_000));

        // 10 % of the target's trade, and no more than the cap.
        let ratio = task(SizingMode::RatioOfTarget { pct: 10.0 }, 500_000_000);
        assert_eq!(ratio.buy_lamports(Some(2_000_000_000)), Ok(200_000_000));
        assert_eq!(ratio.buy_lamports(Some(10_000_000_000)), Ok(500_000_000));
    }

    #[test]
    fn a_buy_below_the_tasks_target_minimum_is_refused() {
        let mut task = sized(
            1,
            Pubkey::new_unique(),
            SizingMode::Fixed { sol: 0.05 },
            500_000_000,
        );
        task.min_target_lamports = Some(1_000_000_000);
        let refused = SkipReason::TargetBelowMinimum {
            minimum_lamports: 1_000_000_000,
        };
        // 0.25 SOL is below the 1 SOL the task asks the target to stake.
        assert_eq!(task.buy_lamports(Some(250_000_000)), Err(refused.clone()));
        assert_eq!(task.buy_lamports(Some(999_999_999)), Err(refused.clone()));
        // Exactly the minimum is copied, and so is a larger trade.
        assert_eq!(task.buy_lamports(Some(1_000_000_000)), Ok(50_000_000));
        assert_eq!(task.buy_lamports(Some(5_000_000_000)), Ok(50_000_000));
        // A trade whose size the signal did not carry cannot be shown to
        // clear the minimum: it is left to the wallet watcher, which reads
        // the size itself and applies the same rule. The two refusals stay
        // distinguishable, because the log line has to say which one it was.
        assert_eq!(
            task.buy_lamports(None),
            Err(SkipReason::MissingTargetSize {
                minimum_lamports: 1_000_000_000
            })
        );
        assert_eq!(task.buy_lamports(Some(0)), Err(refused));

        // Without a minimum nothing changes.
        task.min_target_lamports = None;
        assert_eq!(task.buy_lamports(Some(250_000_000)), Ok(50_000_000));
        assert_eq!(task.buy_lamports(None), Ok(50_000_000));
    }

    #[tokio::test]
    async fn a_ratio_of_the_target_trade_is_capped_at_the_per_trade_limit() {
        let rig = sizing_rig(SizingMode::RatioOfTarget { pct: 10.0 });
        // 10 % of a 2 SOL trade, less the platform fee taken from its input.
        rig.engine.handle(rig.buy_signal(2_000_000_000)).await;
        // 10 % of a 10 SOL trade is 1 SOL: the cap of 0.5 SOL stands.
        rig.engine.handle(rig.buy_signal(10_000_000_000)).await;
        let amounts: Vec<u64> = rig.swaps().iter().map(|built| built.amount_in).collect();
        assert_eq!(amounts, vec![199_000_000, 497_500_000]);
        // 10 % of a 0.005 SOL trade is below the minimum trade size: nothing is
        // built or sent for it.
        let outcome = rig.engine.handle(rig.buy_signal(5_000_000)).await;
        assert!(matches!(
            skipped(&outcome),
            SkipReason::Sizing(reason) if reason.contains("minimum")
        ));
        assert_eq!(rig.swaps().len(), 2, "only the two sized copies were built");
        assert_eq!(rig.submitted().len(), 2, "only the two sized copies left");
    }

    #[tokio::test]
    async fn a_routed_copy_is_sized_by_the_task_too() {
        let rig = sizing_rig(SizingMode::Fixed { sol: 0.05 });
        rig.routes.promising(1_000);
        let outcome = rig.engine.handle(rig.meta_buy(3)).await;
        reported(&outcome);
        assert_eq!(
            rig.routes()[0].amount,
            50_000_000,
            "the router is asked for the fixed size, not the cap"
        );
    }

    #[tokio::test]
    async fn a_ratio_of_an_unknown_target_trade_is_left_to_the_watcher() {
        let rig = sizing_rig(SizingMode::RatioOfTarget { pct: 10.0 });
        rig.routes.promising(1_000);
        let signal = rig.meta_buy(3);
        let outcome = rig.engine.handle(signal.clone()).await;
        assert!(
            matches!(skipped(&outcome), SkipReason::Sizing(_)),
            "a share of an unknown size is not guessed"
        );
        assert!(rig.routes().is_empty(), "no router is asked");
        assert!(rig.submitted().is_empty());
        assert_eq!(
            rig.claims.state(TASK, signal.signature),
            None,
            "the swap is handed back: the wallet watcher may still size it"
        );
    }

    #[tokio::test]
    async fn a_target_buy_below_the_tasks_minimum_is_handed_back_to_the_watcher() {
        let rig = sizing_rig(SizingMode::Fixed { sol: 0.05 });
        let mut task = sized(
            TASK,
            rig.wallet.pubkey(),
            SizingMode::Fixed { sol: 0.05 },
            500_000_000,
        );
        task.min_target_lamports = Some(1_000_000_000);
        rig.engine.tasks.replace(vec![task]);

        let signal = rig.buy_signal(250_000_000);
        let outcome = rig.engine.handle(signal.clone()).await;
        assert_eq!(
            skipped(&outcome),
            &SkipReason::TargetBelowMinimum {
                minimum_lamports: 1_000_000_000
            }
        );
        assert!(rig.swaps().is_empty(), "no swap is built");
        assert!(rig.routes().is_empty(), "no router is asked");
        assert!(rig.submitted().is_empty(), "nothing is sent");
        assert_eq!(
            rig.claims.state(TASK, signal.signature),
            None,
            "the swap is handed back: the wallet watcher applies the same rule"
        );

        // The next delivery of the same swap is refused again, not copied.
        let again = rig.engine.handle(signal).await;
        assert!(matches!(
            skipped(&again),
            SkipReason::TargetBelowMinimum { .. }
        ));
        assert!(rig.submitted().is_empty());

        // A trade at the minimum is copied.
        let outcome = rig.engine.handle(rig.buy_signal(1_000_000_000)).await;
        assert_eq!(reported(&outcome).side, Side::Buy, "the copy is sent");
        assert_eq!(rig.submitted().len(), 1);
    }

    /// The trade the fast path missed: `degen_lotus` bought through Axiom's
    /// router at 12:33:08 with 1.824248708 SOL, while the task copies only
    /// targets that stake at least 1 SOL. The size is in the instruction and
    /// the token still trades on pump.fun's bonding curve, so the minimum is
    /// checked and the copy is built natively against that curve — the
    /// Jupiter/Raptor fallback is never asked.
    #[tokio::test]
    async fn an_axiom_router_buy_clears_the_target_minimum_and_is_built_natively() {
        let rig = sizing_rig(SizingMode::Fixed { sol: 0.0319 });
        let mut task = sized(
            TASK,
            rig.wallet.pubkey(),
            SizingMode::Fixed { sol: 0.0319 },
            100_000_000,
        );
        task.min_target_lamports = Some(1_000_000_000);
        rig.engine.tasks.replace(vec![task]);
        // A router answer exists, but must not be needed.
        rig.routes.promising(1_000);

        let curve =
            crate::chains::solana::swaps::direct::venues::pumpfun_legacy::bonding_curve_address(
                &rig.mint,
            );
        rig.engine
            .markets
            .insert(Box::new(FakeMarket::new(curve, rig.mint, &rig.swaps)));

        let transaction =
            axiom_buy_transaction(&rig.wallet, rig.mint, 1_824_248_708, 47_193_876_282_605);
        let signal = rig.wire_signal(&transaction, SignalSource::PreconfHelius);
        let outcome = rig.engine.handle(signal).await;

        assert_eq!(
            reported(&outcome).side,
            Side::Buy,
            "the fast path takes the buy: {outcome:?}"
        );
        assert!(
            rig.routes().is_empty(),
            "no Jupiter/Raptor quote is asked: the bonding curve is priced locally"
        );
        let swaps = rig.swaps();
        assert_eq!(swaps.len(), 1, "one native swap is built");
        assert_eq!(swaps[0].input_mint, wsol());
        assert_eq!(swaps[0].output_mint, rig.mint);
        assert_eq!(
            swaps[0].amount_in, 31_740_500,
            "the task's fixed size, less the platform fee taken from the input"
        );
        assert_eq!(rig.submitted().len(), 1, "the copy leaves through the Sender");
        let CopyOutcome::Submitted { mirrored, .. } = &outcome else {
            unreachable!("the copy was submitted")
        };
        assert_eq!(
            mirrored.target.map(|trade| trade.sol),
            Some(1.824248708),
            "the ledger shows the target's own stake"
        );
    }

    // ---------------------------------------------------------- log visibility

    #[test]
    fn every_refusal_has_a_compact_label() {
        let cases = [
            (
                SkipReason::Undecodable("no swap instruction of a known venue".to_owned()),
                "unparsed",
            ),
            (SkipReason::AltPending("ALT pending".to_owned()), "alt_pending"),
            (SkipReason::NoTask, "no_task"),
            (SkipReason::AlreadyClaimed, "already_claimed"),
            (SkipReason::ClaimHeld, "claim_held"),
            (SkipReason::CopiedElsewhere, "copied_elsewhere"),
            (SkipReason::Latency("the slot lag is too high".to_owned()), "kill_switch"),
            (
                SkipReason::ColdPool("the pool account could not be read".to_owned()),
                "cold_pool",
            ),
            (SkipReason::NoMarket("no pool".to_owned()), "no_market"),
            (SkipReason::BuildFailed("build".to_owned()), "build_failed"),
            (SkipReason::RouteFailed("route".to_owned()), "route_failed"),
            (SkipReason::NothingToSell, "nothing_to_sell"),
            (SkipReason::ExitModeDisabled, "exit_mode_disabled"),
            (SkipReason::Sizing("sizing".to_owned()), "sizing"),
            (
                SkipReason::MissingTargetSize {
                    minimum_lamports: 1,
                },
                "missing_buy_lamports",
            ),
            (
                SkipReason::TargetBelowMinimum {
                    minimum_lamports: 1,
                },
                "below_min_sol",
            ),
            (
                SkipReason::EntryPremiumTooHigh { premium_bps: 2_562 },
                "entry_premium_too_high",
            ),
            (
                SkipReason::UnmeasuredEntry("no fill to compare".to_owned()),
                "unmeasured_entry",
            ),
        ];
        for (reason, label) in cases {
            assert_eq!(reason.label(), label, "{reason:?}");
        }
    }

    #[test]
    fn a_skipped_signal_is_one_compact_line() {
        let below = CopyOutcome::Skipped(SkipReason::TargetBelowMinimum {
            minimum_lamports: 1_000_000_000,
        });
        assert_eq!(
            signal_log_line("laserstream_ws", &below),
            "helius_copy signal source=laserstream_ws outcome=skipped reason=below_min_sol minimum_lamports=1000000000"
        );

        let unparsed = CopyOutcome::Skipped(SkipReason::Undecodable(
            "no swap instruction of a known venue".to_owned(),
        ));
        assert_eq!(
            signal_log_line("preconf_helius", &unparsed),
            "helius_copy signal source=preconf_helius outcome=skipped reason=unparsed detail=\"no swap instruction of a known venue\""
        );
    }

    // ------------------------------------------------------- the router path

    #[tokio::test]
    async fn a_meta_only_swap_is_routed_and_leads_with_the_sender_instructions() {
        let rig = Rig::new(Options::default());
        rig.routes.promising(950_000);
        let signal = rig.meta_buy(3);
        let outcome = rig.engine.handle(signal.clone()).await;
        let reported = reported(&outcome);
        assert_eq!((reported.side, reported.amount), (Side::Buy, 950_000));

        let request = &rig.routes()[0];
        assert_eq!(
            (
                request.side,
                request.mint,
                request.amount,
                request.slippage_bps
            ),
            (Side::Buy, rig.mint, BUDGET, DEFAULT_SLIPPAGE_BPS)
        );

        let submitted = rig.submitted();
        assert_eq!(submitted.len(), 1);
        assert_eq!(submitted[0].1, 2);
        let transaction = &submitted[0].0;
        let VersionedMessage::V0(message) = &transaction.message else {
            panic!("a routed copy keeps the router's version 0 message")
        };
        let payer = rig.engine.payer.pubkey();
        assert_eq!(message.account_keys[0], payer, "our wallet pays the fee");
        assert!(
            transaction.signatures[0].verify(payer.as_ref(), &transaction.message.serialize()),
            "the copy is signed by our wallet"
        );
        assert_eq!(
            message.recent_blockhash,
            rig.engine.runtime.blockhash.current()
        );

        // The Sender instructions lead; a route through several pools needs the
        // larger compute budget.
        let sender = rig.engine.runtime.sender.config();
        let instructions = rig.instructions_of(0);
        assert_eq!(instructions[0].0, compute_budget::id());
        assert_eq!(
            instructions[0].2,
            ComputeBudgetInstruction::set_compute_unit_limit(
                sender.compute_unit_limit.max(ROUTED_COMPUTE_UNITS)
            )
            .data
        );
        assert_eq!(instructions[1].0, compute_budget::id());
        assert_eq!(
            instructions[1].2,
            ComputeBudgetInstruction::set_compute_unit_price(sender.compute_unit_price).data
        );
        assert_eq!(
            instructions[2].0,
            crate::chains::solana::solana_system_interface::program::id()
        );
        assert_eq!(instructions[2].1[0], payer, "our wallet pays the tip");

        // The router's swap comes last, unchanged.
        let swap = instructions.last().expect("the router's swap");
        assert_eq!(swap.0, FAKE_PROGRAM);
        assert_eq!(swap.1, vec![payer]);
        assert_eq!(swap.2, BUDGET.to_le_bytes().to_vec());

        let position = rig
            .engine
            .positions
            .get(TASK, &rig.mint)
            .expect("the buy is recorded");
        assert_eq!((position.pool, position.dex), (None, DexKind::Router));
        assert_eq!(
            rig.claims.state(TASK, signal.signature),
            Some(ClaimState::Complete)
        );
    }

    #[tokio::test]
    async fn a_router_fallback_is_skipped_when_the_config_disallows_it() {
        let rig = Rig::new(Options {
            fallback: false,
            ..Options::default()
        });
        let outcome = rig.engine.handle(rig.buy_signal(50_000_000)).await;
        assert!(
            matches!(skipped(&outcome), SkipReason::ColdPool(_)),
            "{outcome:?}"
        );

        // A swap no venue builder knows.
        let outcome = rig.engine.handle(rig.meta_buy(4)).await;
        assert!(
            matches!(skipped(&outcome), SkipReason::NoMarket(_)),
            "the native reason stands: {outcome:?}"
        );
        assert!(rig.routes().is_empty(), "no router is asked");
        assert!(rig.submitted().is_empty());
    }

    #[tokio::test]
    async fn a_router_that_builds_nothing_is_reported_as_a_route_failure() {
        let rig = Rig::new(Options::default());
        rig.routes.refusing();
        let signal = rig.meta_buy(5);
        let outcome = rig.engine.handle(signal.clone()).await;
        assert_eq!(
            skipped(&outcome),
            &SkipReason::RouteFailed("no router quotes this pair".to_owned())
        );
        assert!(rig.submitted().is_empty());
        assert_eq!(rig.routes().len(), 1);
        assert!(rig.engine.positions.is_empty());
        assert_eq!(
            rig.claims.state(TASK, signal.signature),
            None,
            "a copy that was not made claims nothing"
        );
    }

    // ------------------------------------------------------------- exits

    #[tokio::test]
    async fn a_target_sell_sells_what_the_copy_holds() {
        let rig = Rig::new(Options {
            warm: true,
            ..Options::default()
        });
        let bought = reported(&rig.engine.handle(rig.buy_signal(50_000_000)).await);

        // The target sells one token; the copy sells its whole position.
        let outcome = rig.engine.handle(rig.sell_signal(1)).await;
        let sold = reported(&outcome);
        assert_eq!((sold.side, sold.amount), (Side::Sell, bought.amount));
        assert_ne!(sold.signature, bought.signature);
        let submitted = rig.submitted();
        assert_eq!(submitted.len(), 2);
        assert_eq!(submitted[1].1, 3, "a sell gets the larger attempt budget");

        let swaps = rig.swaps();
        assert_eq!(swaps.len(), 2);
        assert_eq!(
            (
                swaps[1].input_mint,
                swaps[1].output_mint,
                swaps[1].amount_in
            ),
            (rig.mint, wsol(), bought.amount)
        );
        assert!(
            rig.engine.held(TASK, &rig.mint).is_none(),
            "a sold position is forgotten"
        );
        assert!(rig.recent.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_task_that_owns_its_exits_ignores_a_target_sell() {
        // A task that owns its exits books what it buys, so it needs a book.
        let (_directory, rig) = owning_rig(2).await;
        let bought = reported(&rig.engine.handle(rig.buy_signal(50_000_000)).await);

        // The target sells. A task that owns its exits decides for itself when
        // the copy leaves, so the sell is not mirrored.
        let outcome = rig.engine.handle(rig.sell_signal(1)).await;
        assert_eq!(skipped(&outcome), &SkipReason::ExitModeDisabled);
        assert_eq!(rig.submitted().len(), 1, "only the buy was sent");
        assert_eq!(rig.swaps().len(), 1);
        assert_eq!(
            rig.engine.held(TASK, &rig.mint).map(|held| held.amount),
            Some(bought.amount),
            "the position is still held"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_task_that_owns_its_exits_still_rolls_a_failed_buy_back() {
        let (_directory, rig) = owning_rig(2).await;
        let bought = reported(&rig.engine.handle(rig.buy_signal(50_000_000)).await);
        let task = rig
            .engine
            .tasks
            .find(&rig.wallet.pubkey())
            .expect("the task");

        // The target's buy never landed, so ours is not a position: the
        // rollback leaves whether or not the task mirrors sells.
        let outcome = rig.engine.force_exit(&task, rig.mint).await;
        let sold = reported(&outcome);
        assert_eq!((sold.side, sold.amount), (Side::Sell, bought.amount));
        assert!(rig.engine.held(TASK, &rig.mint).is_none());
    }

    #[tokio::test]
    async fn a_landing_report_refines_the_position_to_what_was_received() {
        let rig = Rig::new(Options {
            warm: true,
            ..Options::default()
        });
        let bought = reported(&rig.engine.handle(rig.buy_signal(50_000_000)).await);
        assert!(bought.amount < 1_234_567);

        rig.engine
            .landed(TASK, &rig.mint, &bought.signature, 1_234_567);

        let held = rig.engine.held(TASK, &rig.mint).expect("still held");
        assert_eq!(
            (held.amount, held.pool, held.dex, held.signature.as_str()),
            (
                1_234_567,
                Some(rig.pool),
                DexKind::PumpFunLegacy,
                bought.signature.as_str()
            )
        );
        let overlay = rig
            .recent
            .get(TASK, &rig.mint)
            .expect("the overlay carries the landing");
        assert_eq!((overlay.amount, overlay.pool), (1_234_567, Some(rig.pool)));

        // The exit sells what was received, not what was promised.
        let outcome = rig.engine.handle(rig.sell_signal(1)).await;
        assert_eq!(reported(&outcome).amount, 1_234_567);
        assert_eq!(rig.swaps()[1].amount_in, 1_234_567);
    }

    #[tokio::test]
    async fn a_late_landing_report_does_not_displace_a_newer_buy() {
        let rig = Rig::new(Options {
            warm: true,
            ..Options::default()
        });
        let first = reported(&rig.engine.handle(rig.buy_signal(50_000_000)).await);
        // The newer buy is built in a later slot, on the blockhash that slot
        // brings. On one blockhash, two equally sized copies of a token differ
        // only by the tip account each draws at random, so one pair in ten is
        // the same transaction, with the same signature.
        rig.engine.runtime.blockhash.set(Hash::new_unique());
        let second = reported(&rig.engine.handle(rig.buy_signal(70_000_000)).await);
        assert_ne!(first.signature, second.signature);

        // The first buy lands after the second was already submitted.
        rig.engine.landed(TASK, &rig.mint, &first.signature, 111);
        assert_eq!(
            rig.engine.held(TASK, &rig.mint).map(|held| held.amount),
            Some(second.amount)
        );
        assert!(
            rig.recent.get(TASK, &rig.mint).is_none(),
            "a rebuilt engine must not sell the superseded buy's amount"
        );

        // The second buy's landing is the one the overlay carries.
        rig.engine.landed(TASK, &rig.mint, &second.signature, 222);
        assert_eq!(
            rig.restarted()
                .engine
                .held(TASK, &rig.mint)
                .map(|held| held.amount),
            Some(222)
        );
    }

    /// The overlay: a sell that arrives seconds after our buy landed, before the
    /// SQLite book carries the position, sells what the buy really received.
    #[tokio::test]
    async fn a_fast_exit_sells_the_amount_the_overlay_recorded() {
        let rig = Rig::new(Options::default());
        rig.routes.promising(900_000);
        let bought = reported(&rig.engine.handle(rig.meta_buy(6)).await);
        assert_eq!(
            bought.amount, 900_000,
            "until it lands, a position holds the quoted minimum"
        );

        // The landing of our buy reported what it really received.
        rig.engine
            .landed(TASK, &rig.mint, &bought.signature, 1_234_567);

        // The stack is rebuilt before the book has learned of the position.
        let restarted = rig.restarted();
        assert!(
            restarted.engine.positions.is_empty(),
            "a rebuilt engine starts empty"
        );
        let held = restarted
            .engine
            .held(TASK, &rig.mint)
            .expect("the overlay answers");
        assert_eq!((held.amount, held.pool), (1_234_567, None));

        // A fast target sell.
        let outcome = restarted.engine.handle(restarted.meta_sell(7)).await;
        let sold = reported(&outcome);
        assert_eq!((sold.side, sold.amount), (Side::Sell, 1_234_567));
        assert_eq!(
            restarted
                .routes()
                .last()
                .map(|request| (request.side, request.amount)),
            Some((Side::Sell, 1_234_567))
        );
        assert_eq!(
            restarted
                .instructions_of(1)
                .last()
                .map(|(_, _, data)| data.clone()),
            Some(1_234_567u64.to_le_bytes().to_vec()),
            "the routed exit sells the received amount"
        );
        assert!(
            restarted.engine.held(TASK, &rig.mint).is_none(),
            "nothing is left to sell"
        );

        // The rollback of a buy the book does not carry yet.
        let again = reported(&restarted.engine.handle(restarted.meta_buy(8)).await);
        restarted
            .engine
            .landed(TASK, &rig.mint, &again.signature, 2_000_000);
        let task = restarted
            .engine
            .tasks
            .find(&restarted.wallet.pubkey())
            .expect("the task");
        let outcome = restarted.engine.force_exit(&task, restarted.mint).await;
        assert_eq!(
            (reported(&outcome).side, reported(&outcome).amount),
            (Side::Sell, 2_000_000)
        );
        assert_eq!(
            restarted.routes().last().map(|request| request.amount),
            Some(2_000_000)
        );
        assert!(restarted.engine.held(TASK, &rig.mint).is_none());
        assert_eq!(
            restarted.submitted().len(),
            4,
            "a buy, its fast sell, a buy and its rollback"
        );
    }

    #[tokio::test]
    async fn an_abandoned_buy_leaves_nothing_to_sell() {
        let rig = Rig::new(Options {
            warm: true,
            ..Options::default()
        });
        let bought = reported(&rig.engine.handle(rig.buy_signal(50_000_000)).await);
        rig.engine.landed(TASK, &rig.mint, &bought.signature, 1_000);
        assert!(rig.engine.held(TASK, &rig.mint).is_some());

        rig.engine.abandon(TASK, &rig.mint, &bought.signature);
        assert!(rig.engine.held(TASK, &rig.mint).is_none());
        assert!(rig.engine.positions.is_empty() && rig.recent.is_empty());

        let outcome = rig.engine.handle(rig.sell_signal(1)).await;
        assert_eq!(skipped(&outcome), &SkipReason::NothingToSell);
        let task = rig
            .engine
            .tasks
            .find(&rig.wallet.pubkey())
            .expect("the task");
        let outcome = rig.engine.force_exit(&task, rig.mint).await;
        assert_eq!(skipped(&outcome), &SkipReason::NothingToSell);
        assert_eq!(rig.submitted().len(), 1, "no exit was sent");
    }

    #[tokio::test]
    async fn a_sell_of_an_unheld_token_is_refused_until_the_position_exists() {
        let rig = Rig::new(Options {
            warm: true,
            ..Options::default()
        });
        let signal = rig.sell_signal(1);
        let outcome = rig.engine.handle(signal.clone()).await;
        assert_eq!(skipped(&outcome), &SkipReason::NothingToSell);
        assert_eq!(
            rig.claims.state(TASK, signal.signature),
            None,
            "nothing was copied, so nothing is claimed"
        );

        // The landing of a buy the book does not carry yet.
        rig.recent.insert(RecentBuy {
            task_id: TASK,
            mint: rig.mint,
            pool: Some(rig.pool),
            dex: DexKind::PumpFunLegacy,
            amount: 7_000,
            signature: "our-buy".to_owned(),
            landed_at: Instant::now(),
        });
        let outcome = rig.engine.handle(signal).await;
        assert_eq!(
            (reported(&outcome).side, reported(&outcome).amount),
            (Side::Sell, 7_000)
        );
    }

    // ------------------------------------------- one target swap, one copy

    #[tokio::test]
    async fn a_claim_held_elsewhere_skips_the_copy_without_burning_the_signature() {
        let rig = Rig::new(Options {
            warm: true,
            ..Options::default()
        });
        let signal = rig.buy_signal(50_000_000);
        assert_eq!(
            rig.claims.claim(TASK, signal.signature),
            Claim::Acquired,
            "the wallet watcher is executing the swap"
        );

        let outcome = rig.engine.handle(signal.clone()).await;
        assert_eq!(skipped(&outcome), &SkipReason::ClaimHeld);
        assert!(rig.submitted().is_empty() && rig.swaps().is_empty());
        assert_eq!(
            rig.claims.state(TASK, signal.signature),
            Some(ClaimState::Pending),
            "the other path's claim is left alone"
        );

        // The watcher hands the swap back: the copy gets its turn.
        rig.claims.release(TASK, signal.signature);
        let outcome = rig.engine.handle(signal).await;
        assert_eq!(reported(&outcome).side, Side::Buy);
        assert_eq!(rig.submitted().len(), 1);
    }

    #[tokio::test]
    async fn a_swap_another_path_copied_is_not_copied_again() {
        let rig = Rig::new(Options {
            warm: true,
            ..Options::default()
        });
        let signal = rig.buy_signal(50_000_000);
        assert_eq!(rig.claims.claim(TASK, signal.signature), Claim::Acquired);
        rig.claims.complete(TASK, signal.signature);

        let outcome = rig.engine.handle(signal).await;
        assert_eq!(skipped(&outcome), &SkipReason::CopiedElsewhere);
        assert!(rig.submitted().is_empty() && rig.swaps().is_empty());
    }

    #[tokio::test]
    async fn a_sell_another_path_copied_closes_this_engines_view_of_the_position() {
        let rig = Rig::new(Options {
            warm: true,
            ..Options::default()
        });
        let bought = reported(&rig.engine.handle(rig.buy_signal(50_000_000)).await);
        let sell = rig.sell_signal(1);
        assert_eq!(rig.claims.claim(TASK, sell.signature), Claim::Acquired);
        rig.claims.complete(TASK, sell.signature);

        let outcome = rig.engine.handle(sell).await;
        assert_eq!(skipped(&outcome), &SkipReason::CopiedElsewhere);
        assert_eq!(
            rig.submitted().len(),
            1,
            "the watcher's sell stands for the copy's"
        );
        assert!(
            rig.engine.held(TASK, &rig.mint).is_none(),
            "the position is gone"
        );
        assert!(rig.recent.is_empty());
        assert_ne!(bought.signature, "");
    }

    #[tokio::test]
    async fn a_refused_copy_hands_its_claim_back() {
        let rig = Rig::new(Options {
            warm: true,
            ..Options::default()
        });
        let signal = rig.buy_signal(50_000_000);
        rig.submitted.refuse.store(true, Ordering::Relaxed);

        let outcome = rig.engine.handle(signal.clone()).await;
        assert!(
            matches!(skipped(&outcome), SkipReason::BuildFailed(_)),
            "{outcome:?}"
        );
        assert!(
            rig.engine.positions.is_empty(),
            "a copy that was not sent holds nothing"
        );
        assert_eq!(
            rig.claims.state(TASK, signal.signature),
            None,
            "the watcher may still copy the swap"
        );

        // The next delivery of the same swap gets its own turn.
        rig.submitted.refuse.store(false, Ordering::Relaxed);
        let outcome = rig.engine.handle(signal).await;
        assert_eq!(reported(&outcome).side, Side::Buy);
        assert_eq!(rig.submitted().len(), 2);
    }

    // ---------------------------------------------------------- paper tasks

    #[tokio::test]
    async fn a_paper_task_hands_its_copy_to_the_paper_book_without_a_claim() {
        let rig = Rig::new(Options {
            paper: true,
            ..Options::default()
        });
        let signal = rig.buy_signal(1_000_000);
        // The chain's head is two slots past the target's when the transaction
        // reaches the fast path.
        rig.engine.runtime.live_slots.observe_slot(SLOT + 2);
        let outcome = rig.engine.handle(signal.clone()).await;
        let CopyOutcome::Paper(copy) = &outcome else {
            panic!("expected a paper copy, got {outcome:?}")
        };
        assert_eq!(
            (copy.task_id, copy.wallet, copy.mint),
            (TASK, rig.wallet.pubkey(), rig.mint)
        );
        assert_eq!((copy.side, copy.dex), (Side::Buy, DexKind::PumpFunLegacy));
        assert_eq!(copy.target_sol, 0.001);
        assert_eq!(copy.target_tokens, 0.0, "unknown decimals are not guessed");
        assert_eq!(copy.slot, SLOT);
        assert_eq!(
            copy.target_signature,
            Signature::from(signal.signature).to_string()
        );

        // The activity the paper pipeline records, addressed to the task.
        let activity = copy.activity();
        assert_eq!(activity.subject, rig.wallet.pubkey().to_string());
        assert_eq!(activity.signature, copy.target_signature);
        assert_eq!(activity.slot, SLOT);
        assert!(activity.success && !activity.backfill);
        assert_eq!(activity.sources, vec![WatchSource::Copy { task_id: TASK }]);
        let ActivityKind::Swap {
            mint,
            side,
            native_amount,
            token_amount,
            venue,
            price_native,
        } = &activity.kind
        else {
            panic!("a swap activity")
        };
        assert_eq!(
            (mint, side, *native_amount, *token_amount),
            (&rig.mint.to_string(), &SwapSide::Buy, 0.001, 0.0)
        );
        assert_eq!(venue.as_deref(), Some("pump_fun_legacy"));
        assert_eq!(*price_native, None, "no price without a token amount");

        // The fast path's arrival distance, in slots, travels with the activity:
        // the paper pipeline records it with the copy it books.
        assert_eq!(copy.latency.slot_delta, Some(2));
        assert_eq!(copy.activity().slot_delta, copy.latency.slot_delta);

        assert!(
            rig.submitted().is_empty() && rig.routes().is_empty(),
            "a paper copy sends nothing"
        );
        assert!(
            rig.claims.is_empty(),
            "and claims nothing: the paper pipeline refuses a second recording itself"
        );
    }

    // ---------------------------------------------------------- the clock

    #[tokio::test]
    async fn the_signal_slot_moves_the_clock_only_after_the_decision() {
        let rig = Rig::new(Options {
            warm: true,
            ..Options::default()
        });
        let live = &rig.engine.runtime.live_slots;
        assert_eq!(live.current_slot(), SLOT);

        // A signal for the next slot is judged against the clock as it is.
        let mut next = rig.buy_signal(50_000_000);
        next.slot = Some(SLOT + 1);
        let ahead = reported(&rig.engine.handle(next).await);
        assert_eq!(ahead.latency.slot, Some(SLOT + 1));
        assert_eq!(ahead.latency.slot_delta, Some(0));
        assert_eq!(
            live.current_slot(),
            SLOT + 1,
            "the clock follows the signal afterwards"
        );

        // A signal for a slot the clock has left behind is late by the distance.
        let behind = reported(&rig.engine.handle(rig.buy_signal(50_000_000)).await);
        assert_eq!(
            (behind.latency.slot, behind.latency.slot_delta),
            (Some(SLOT), Some(1))
        );
    }

    #[tokio::test]
    async fn a_late_signal_is_refused_before_anything_is_claimed() {
        let rig = Rig::new(Options {
            warm: true,
            strict_clock: true,
            ..Options::default()
        });
        let mut signal = rig.buy_signal(50_000_000);
        signal.slot = Some(SLOT - 1);
        let outcome = rig.engine.handle(signal.clone()).await;
        assert!(
            matches!(skipped(&outcome), SkipReason::Latency(_)),
            "{outcome:?}"
        );
        assert!(rig.submitted().is_empty() && rig.swaps().is_empty());
        assert_eq!(
            rig.claims.state(TASK, signal.signature),
            None,
            "a refused copy claims nothing"
        );

        // The same swap, on time, is copied.
        signal.slot = Some(SLOT);
        let outcome = rig.engine.handle(signal).await;
        assert_eq!(reported(&outcome).side, Side::Buy);
    }

    // ------------------------------------------------- the positions book
    //
    // A task that owns its exits books what the fast path bought. The buy holds
    // the mint's place in the positions book from before it is sent until it is
    // settled, and the round is booked once the chain confirms it.

    /// A real positions book, a token store and `slots` trading slots in a data
    /// directory of their own. No chain runtime is installed: nothing here may
    /// reach a node.
    pub(crate) async fn positions_book(slots: usize) -> tempfile::TempDir {
        config();
        let directory = tempfile::tempdir().expect("a data directory of its own");
        std::env::set_var("SCREENERBOT_DATA_DIR", directory.path());
        crate::chains::solana::accounts::configure_test_trading_wallet();
        crate::paths::ensure_all_directories().expect("create data directories");
        let path = crate::chains::get_tokens_db_path();
        let tokens = std::sync::Arc::new(
            crate::tokens::TokenDatabase::new(
                &path.to_string_lossy(),
                crate::chains::ChainId::Solana,
            )
            .expect("open the token store"),
        );
        crate::tokens::install_database(tokens);
        crate::positions::initialize_positions_database()
            .await
            .expect("open the positions store");
        crate::positions::state::init_global_position_semaphore(slots);
        directory
    }

    /// A rig whose one task owns its exits, over a book with `slots` slots.
    pub(crate) async fn owning_rig(slots: usize) -> (tempfile::TempDir, Rig) {
        let directory = positions_book(slots).await;
        let rig = Rig::new(Options {
            warm: true,
            ..Options::default()
        });
        rig.engine.tasks.replace(vec![stored(
            TASK,
            rig.wallet.pubkey(),
            BUDGET,
            crate::trader::copy::ExitMode::BuyOnly,
        )]);
        (directory, rig)
    }

    /// An open round of `mint` the positions book already holds, stored and in
    /// memory.
    async fn open_round(mint: &Pubkey) -> i64 {
        let mut position =
            crate::positions::types::Position::opening(crate::positions::types::Opening {
                mint: mint.to_string(),
                symbol: "HELD".to_owned(),
                name: "Held".to_owned(),
                entry_price: 1.0,
                entry_time: Utc::now(),
                size_native: 0.1,
                entry_signature: None,
                origin: crate::positions::types::PositionOrigin::Manual,
                management: crate::positions::types::PositionManagement::UserOnly,
                entry_liquidity: None,
                book: crate::positions::types::Book::Live,
            });
        position.id = None;
        let id = crate::positions::db::save_position(&position)
            .await
            .expect("persist the open round");
        position.id = Some(id);
        crate::positions::state::add_position(position).await;
        id
    }

    /// The landing the tracker reports for a copy of `mint` that received
    /// `amount`.
    fn landed(
        mint: Pubkey,
        signature: &str,
        amount: u64,
    ) -> crate::helius::reconcile::LandedPosition {
        crate::helius::reconcile::LandedPosition {
            task_id: TASK,
            mint,
            signature: signature.to_owned(),
            amount,
            slot_delta: Some(1),
        }
    }

    /// Whether the book holds `mint` open, or is opening it.
    async fn holds(mint: &Pubkey) -> bool {
        crate::positions::state::holds_open_round(&mint.to_string()).await
    }

    /// Whether `mint` is marked as a swap in flight.
    async fn in_flight(mint: &Pubkey) -> bool {
        crate::positions::state::mints_with_pending_swaps()
            .await
            .contains(&mint.to_string())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_task_that_owns_its_exits_does_not_buy_what_the_book_holds() {
        let (_directory, rig) = owning_rig(2).await;
        let held = open_round(&rig.mint).await;

        let outcome = rig.engine.handle(rig.buy_signal(50_000_000)).await;

        assert_eq!(skipped(&outcome).label(), "book_unavailable");
        assert!(
            rig.submitted().is_empty(),
            "a buy that cannot be booked is not sent"
        );
        assert_eq!(
            crate::positions::state::get_open_round_by_mint(&rig.mint.to_string())
                .await
                .and_then(|position| position.id),
            Some(held),
            "the round the book holds is untouched"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_task_that_owns_its_exits_holds_the_mints_place_until_the_buy_is_settled() {
        let (_directory, rig) = owning_rig(2).await;

        let bought = reported(&rig.engine.handle(rig.buy_signal(50_000_000)).await);

        assert_eq!(bought.side, Side::Buy);
        assert!(
            holds(&rig.mint).await,
            "no second open of the mint starts while the buy is in flight"
        );
        assert!(
            in_flight(&rig.mint).await,
            "the wallet-history sync leaves the mint to the trader"
        );

        // A second buy of the same token, from another transaction of the
        // target, finds the place taken.
        rig.routes.promising(900_000);
        let outcome = rig.engine.handle(rig.meta_buy(9)).await;
        assert_eq!(skipped(&outcome).label(), "book_unavailable");
        assert_eq!(rig.submitted().len(), 1, "only the first buy was sent");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_buy_the_sender_refuses_gives_the_mints_place_back() {
        let (_directory, rig) = owning_rig(2).await;
        rig.submitted.refuse.store(true, Ordering::Relaxed);

        let outcome = rig.engine.handle(rig.buy_signal(50_000_000)).await;

        assert_eq!(skipped(&outcome).label(), "build_failed");
        assert!(!holds(&rig.mint).await, "the place is given back");
        assert!(!in_flight(&rig.mint).await);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_buy_the_chain_rejects_gives_the_mints_place_back() {
        let (_directory, rig) = owning_rig(2).await;
        let bought = reported(&rig.engine.handle(rig.buy_signal(50_000_000)).await);

        rig.engine.abandon(TASK, &rig.mint, &bought.signature);

        assert!(!holds(&rig.mint).await, "the place is given back");
        assert!(!in_flight(&rig.mint).await);
        assert!(rig.engine.held(TASK, &rig.mint).is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_buy_the_chain_never_confirms_gives_the_mints_place_back() {
        let (_directory, rig) = owning_rig(2).await;
        let bought = reported(&rig.engine.handle(rig.buy_signal(50_000_000)).await);

        rig.engine.unconfirmed(TASK, &rig.mint, &bought.signature);

        assert!(!holds(&rig.mint).await, "the place is given back");
        assert!(!in_flight(&rig.mint).await);
        assert!(
            rig.engine.held(TASK, &rig.mint).is_some(),
            "the engine still holds what it sent: whether it landed is unknown"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_rollback_gives_the_mints_place_back() {
        let (_directory, rig) = owning_rig(2).await;
        let bought = reported(&rig.engine.handle(rig.buy_signal(50_000_000)).await);
        let task = rig
            .engine
            .tasks
            .find(&rig.wallet.pubkey())
            .expect("the task");

        let outcome = rig.engine.force_exit(&task, rig.mint).await;

        let sold = reported(&outcome);
        assert_eq!((sold.side, sold.amount), (Side::Sell, bought.amount));
        assert!(!holds(&rig.mint).await, "the place is given back");
        assert!(!in_flight(&rig.mint).await);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_landed_buy_of_a_task_that_owns_its_exits_is_booked_as_its_open_round() {
        let (_directory, rig) = owning_rig(2).await;
        crate::tokens::cache_decimals(crate::chains::ChainId::Solana, &rig.mint.to_string(), 6);
        let bought = reported(&rig.engine.handle(rig.buy_signal(50_000_000)).await);

        let id = rig
            .engine
            .book(landed(rig.mint, &bought.signature, 1_234_567))
            .await
            .expect("the buy is booked")
            .expect("the buy held a place in the book");

        let stored = crate::positions::db::get_position_by_id(id)
            .await
            .expect("read the row")
            .expect("the row exists");
        assert_eq!(stored.mint, rig.mint.to_string());
        assert_eq!(
            stored.origin,
            crate::positions::types::PositionOrigin::Copy {
                task_id: TASK,
                source_wallet: rig.wallet.pubkey().to_string(),
            }
        );
        assert_eq!(
            stored.management,
            crate::positions::types::PositionManagement::AutoTrader
        );
        assert_eq!(
            stored.entry_transaction_signature.as_deref(),
            Some(bought.signature.as_str())
        );
        assert_eq!(stored.entry_size_native, BUDGET as f64 / LAMPORTS_PER_SOL);
        assert!(
            (stored.entry_price - 0.1 / 1.234_567).abs() < 1e-9,
            "priced from what was spent and what was received: {}",
            stored.entry_price
        );
        assert!(
            crate::positions::state::get_open_round_by_mint(&rig.mint.to_string())
                .await
                .is_some(),
            "the round is in memory"
        );
        assert!(!in_flight(&rig.mint).await);
        assert!(
            rig.engine.held(TASK, &rig.mint).is_none(),
            "the positions book owns the round now"
        );

        // The place is gone: the same landing a second time books nothing.
        let again = rig
            .engine
            .book(landed(rig.mint, &bought.signature, 1_234_567))
            .await
            .expect("a landing without a place is not an error");
        assert_eq!(again, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_landed_buy_of_a_task_that_mirrors_is_not_booked() {
        let _directory = positions_book(2).await;
        let rig = Rig::new(Options {
            warm: true,
            ..Options::default()
        });
        let bought = reported(&rig.engine.handle(rig.buy_signal(50_000_000)).await);

        let booked = rig
            .engine
            .book(landed(rig.mint, &bought.signature, 1_234_567))
            .await
            .expect("a landing without a place is not an error");

        assert_eq!(booked, None);
        assert!(
            crate::positions::state::get_open_round_by_mint(&rig.mint.to_string())
                .await
                .is_none(),
            "a mirrored position stays the engine's"
        );
        assert!(rig.engine.held(TASK, &rig.mint).is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_landing_report_of_another_copy_is_not_booked() {
        let (_directory, rig) = owning_rig(2).await;
        let _bought = reported(&rig.engine.handle(rig.buy_signal(50_000_000)).await);

        let refusal = rig
            .engine
            .book(landed(rig.mint, "another-copy", 1_234_567))
            .await
            .expect_err("a landing that is not the buy in flight is refused");

        assert!(!refusal.is_empty());
        assert!(holds(&rig.mint).await, "the buy in flight keeps its place");
        assert!(
            crate::positions::state::get_open_round_by_mint(&rig.mint.to_string())
                .await
                .is_none(),
            "nothing was booked"
        );
    }
}
