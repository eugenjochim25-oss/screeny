// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Background caches that keep the copy hot path free of RPC calls.
//!
//! A copy trade must reach Helius Sender without a single synchronous RPC round
//! trip: every await between "signal received" and "POST sent" is latency the
//! target's transaction does not pay. Both values a built transaction needs --
//! a recent blockhash and a competitive priority fee -- are therefore refreshed
//! by background tasks and read lock-free from the hot path.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use serde_json::{json, Value};
use tokio::sync::watch;

use crate::chains::solana::solana_sdk::hash::Hash;
use crate::logger::{self, LogTag};

/// The commitment a copy transaction's blockhash is read at.
///
/// `Confirmed` rather than `Finalized`: the finalized tip is ~32 slots behind,
/// and every one of those slots is validity the transaction can never spend.
pub const BLOCKHASH_COMMITMENT: &str = "confirmed";

/// A subscription-free always-current blockhash.
#[derive(Debug)]
pub struct BlockhashCache {
    current: ArcSwap<Hash>,
    updated: Mutex<Option<Instant>>,
}

impl BlockhashCache {
    /// An empty cache. [`Self::current`] returns the default hash until the first
    /// poll lands, so a caller that races startup must check [`Self::is_ready`].
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            current: ArcSwap::from_pointee(Hash::default()),
            updated: Mutex::new(None),
        })
    }

    /// The blockhash to build against, lock-free.
    pub fn current(&self) -> Hash {
        **self.current.load()
    }

    /// Whether a real blockhash has been fetched at least once.
    pub fn is_ready(&self) -> bool {
        self.updated
            .lock()
            .map(|slot| slot.is_some())
            .unwrap_or(false)
    }

    /// The age of the cached value, if there is one.
    pub fn age(&self) -> Option<Duration> {
        self.updated
            .lock()
            .ok()
            .and_then(|slot| *slot)
            .map(|instant| instant.elapsed())
    }

    /// Publish a freshly fetched blockhash.
    pub fn set(&self, blockhash: Hash) {
        self.current.store(Arc::new(blockhash));
        if let Ok(mut slot) = self.updated.lock() {
            *slot = Some(Instant::now());
        }
    }

    /// Refresh the cache every `interval` until `shutdown` flips.
    ///
    /// A failed poll keeps the previous blockhash: a stale one still gives the
    /// transaction a short window, while dropping it would stop every copy.
    pub async fn run(
        self: Arc<Self>,
        client: reqwest::Client,
        rpc_url: String,
        interval: Duration,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
                _ = ticker.tick() => {
                    match fetch_blockhash(&client, &rpc_url).await {
                        Ok(blockhash) => self.set(blockhash),
                        Err(detail) => logger::warning(
                            LogTag::System,
                            &format!(
                                "Helius blockhash poll failed against {}: {detail}",
                                logger::redact_url(&rpc_url)
                            ),
                        ),
                    }
                }
            }
        }
    }
}

/// A lock-free priority fee estimate in micro-lamports per compute unit.
#[derive(Debug)]
pub struct PriorityFeeCache {
    micro_lamports: AtomicU64,
}

impl PriorityFeeCache {
    /// A cache seeded with `initial` micro-lamports, used until the first poll.
    pub fn new(initial: u64) -> Arc<Self> {
        Arc::new(Self {
            micro_lamports: AtomicU64::new(initial),
        })
    }

    /// The current estimate, never below `floor`.
    pub fn micro_lamports(&self, floor: u64) -> u64 {
        self.micro_lamports.load(Ordering::Relaxed).max(floor)
    }

    /// Publish a new estimate.
    pub fn set(&self, micro_lamports: u64) {
        self.micro_lamports.store(micro_lamports, Ordering::Relaxed);
    }

    /// Refresh the estimate every `interval` until `shutdown` flips.
    pub async fn run(
        self: Arc<Self>,
        client: reqwest::Client,
        rpc_url: String,
        priority_level: String,
        account_keys: Vec<String>,
        interval: Duration,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
                _ = ticker.tick() => {
                    match fetch_priority_fee(&client, &rpc_url, &priority_level, &account_keys).await {
                        Ok(estimate) => self.set(estimate),
                        Err(detail) => logger::debug(
                            LogTag::System,
                            &format!(
                                "Helius priority-fee poll failed against {}: {detail}",
                                logger::redact_url(&rpc_url)
                            ),
                        ),
                    }
                }
            }
        }
    }
}

/// POST one JSON-RPC request and return its `result`.
pub(crate) async fn rpc_call(
    client: &reqwest::Client,
    url: &str,
    body: Value,
) -> Result<Value, String> {
    let response = client
        .post(url)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("request failed: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    let payload: Value = response
        .json()
        .await
        .map_err(|e| format!("response is not JSON: {e}"))?;
    if let Some(error) = payload.get("error") {
        return Err(format!("RPC error: {error}"));
    }
    payload
        .get("result")
        .cloned()
        .ok_or_else(|| "response carries no result".to_owned())
}

/// Read the latest blockhash at [`BLOCKHASH_COMMITMENT`].
pub async fn fetch_blockhash(client: &reqwest::Client, url: &str) -> Result<Hash, String> {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "getLatestBlockhash",
        "params": [{ "commitment": BLOCKHASH_COMMITMENT }],
    });
    let result = rpc_call(client, url, body).await?;
    parse_blockhash(&result)
}

/// Pull the base58 blockhash out of a `getLatestBlockhash` result.
pub fn parse_blockhash(result: &Value) -> Result<Hash, String> {
    let encoded = result
        .get("value")
        .and_then(|value| value.get("blockhash"))
        .and_then(Value::as_str)
        .ok_or_else(|| "result carries no blockhash".to_owned())?;
    encoded
        .parse::<Hash>()
        .map_err(|e| format!("blockhash is not a base58 hash: {e}"))
}

/// Ask Helius for a priority-fee estimate at `priority_level`.
pub async fn fetch_priority_fee(
    client: &reqwest::Client,
    url: &str,
    priority_level: &str,
    account_keys: &[String],
) -> Result<u64, String> {
    let mut options = json!({ "priorityLevel": priority_level });
    if !account_keys.is_empty() {
        options["accountKeys"] = json!(account_keys);
    }
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "getPriorityFeeEstimate",
        "params": [options],
    });
    let result = rpc_call(client, url, body).await?;
    parse_priority_fee(&result)
}

/// Pull the estimate out of a `getPriorityFeeEstimate` result.
pub fn parse_priority_fee(result: &Value) -> Result<u64, String> {
    let value = result
        .get("priorityFeeEstimate")
        .ok_or_else(|| "result carries no priorityFeeEstimate".to_owned())?;
    let estimate = value
        .as_f64()
        .or_else(|| value.get("priorityFeeEstimate").and_then(Value::as_f64))
        .ok_or_else(|| "priorityFeeEstimate is not a number".to_owned())?;
    if !estimate.is_finite() || estimate < 0.0 {
        return Err(format!(
            "priority fee estimate is not a positive number: {estimate}"
        ));
    }
    Ok(estimate.round() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blockhash_result_is_parsed_into_a_hash() {
        let result = json!({
            "context": { "slot": 1 },
            "value": { "blockhash": "11111111111111111111111111111111", "lastValidBlockHeight": 9 },
        });
        assert_eq!(parse_blockhash(&result).unwrap(), Hash::default());
    }

    #[test]
    fn a_blockhash_result_without_a_hash_is_an_error() {
        assert!(parse_blockhash(&json!({ "value": {} })).is_err());
        assert!(parse_blockhash(&json!({ "value": { "blockhash": "not-base58!" } })).is_err());
    }

    #[test]
    fn a_priority_fee_estimate_is_rounded_to_whole_micro_lamports() {
        assert_eq!(
            parse_priority_fee(&json!({ "priorityFeeEstimate": 12_345.6 })).unwrap(),
            12_346
        );
        assert_eq!(
            parse_priority_fee(&json!({ "priorityFeeEstimate": 0 })).unwrap(),
            0
        );
    }

    #[test]
    fn a_negative_or_missing_priority_fee_is_an_error() {
        assert!(parse_priority_fee(&json!({ "priorityFeeEstimate": -1 })).is_err());
        assert!(parse_priority_fee(&json!({})).is_err());
    }

    #[test]
    fn the_blockhash_cache_serves_the_last_published_value() {
        let cache = BlockhashCache::new();
        assert!(!cache.is_ready());
        let blockhash = Hash::new_unique();
        cache.set(blockhash);
        assert!(cache.is_ready());
        assert_eq!(cache.current(), blockhash);
        assert!(cache.age().is_some());
    }

    #[test]
    fn the_priority_fee_cache_never_returns_below_its_floor() {
        let cache = PriorityFeeCache::new(1_000);
        assert_eq!(cache.micro_lamports(2_000), 2_000);
        assert_eq!(cache.micro_lamports(500), 1_000);
        cache.set(9_000);
        assert_eq!(cache.micro_lamports(500), 9_000);
    }
}
