// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Token data: one per-chain store of token identity, market, security and pool data, and the
//! services that keep it current.
//!
//! - Storage: `database` and `schema` own the per-chain SQLite store; `store` and `filtered`
//!   hold the assembled and filtered views the rest of the app reads.
//! - Sources: `market` (DexScreener, GeckoTerminal), `security` (Rugcheck) and `pool_data`
//!   fetch and merge what each provider reports; the API clients live in `crate::apis`.
//! - Freshness: `updates` schedules refreshes by `priorities` under the provider rate limits,
//!   `discovery` admits new tokens, and `cleanup` and `retention` bound what is kept.
//! - Domain: `types` holds the core types, `decimals` the cached decimals lookup, and
//!   `service` the service-manager integration.

pub mod authority_cache;
pub mod cleanup;
pub(crate) mod column_names;
pub mod copy_bootstrap;
pub mod creator_reputation;
#[cfg(test)]
mod creator_reputation_tests;
pub mod database;
pub mod decimals;
pub mod discovery;
mod discovery_sources;
mod error;
pub mod favorites;
pub mod filtered;
pub mod market;
pub mod media;
mod migrations;
pub mod pool_data;
pub use pool_data as pools;
pub mod priorities;
pub mod retention;
pub mod schema;
pub mod search;
pub mod security;
pub mod service;
pub mod store;
pub mod types;
#[cfg(test)]
mod types_tests;
pub mod updates;

use crate::apis::geckoterminal::RequestLane;
use crate::chains::ChainId;

// Re-export main types for convenience
pub use database::{
    batch_update_priority_async,
    cleanup_rejection_history_async,
    cleanup_rejection_stats_async,
    // Async wrappers for external code
    count_tokens_async,
    count_tokens_no_market_async,
    get_all_tokens_for_filtering_async,
    get_all_tokens_optional_market_async,
    get_full_token_async,
    get_market_prices_sol_async,
    get_recent_rejections_async,
    get_rejected_tokens_async,
    get_rejection_stats_aggregated_async,
    get_rejection_stats_async,
    get_rejection_stats_with_time_filter_async,
    get_token_async,
    get_token_info_batch_async,
    get_tokens_no_market_async,
    // Per-chain database handles
    install_database,
    is_automatic_source,
    list_blacklisted_tokens_async,
    record_filter_build_async,
    uninstall_databases,
    BlacklistSource,
    BlacklistWrite,
    FilterBuildWrite,
    FilterOutcome,
    FilterRejectionRecord,
    RecentRejectionRow,
    TokenBlacklistRecord,
    TokenDatabase,
};
pub use discovery::DiscoveryRecord;
pub use discovery_sources::{DiscoveryFeed, DiscoveryFeedFn};
pub use filtered::{
    clear_filtered_results, get_blacklisted_tokens, get_counts as get_filtered_counts,
    get_filtered_lists, get_last_update_time as get_filtered_last_update, get_passed_tokens,
    get_rejected_tokens, get_tokens_with_open_positions, get_tokens_with_pool_price,
    store_filtered_results, FilteredListCounts, FilteredTokenLists,
};
pub use market::{dexscreener, geckoterminal};
pub use security::rugcheck;

// Domain types from types.rs
pub use error::{Error, Result};
pub use types::{
    DataSource, DexScreenerData, GeckoTerminalData, MarketCheck, MarketDataBundle, RugcheckData,
    SecurityRisk, SocialLink, Token, TokenHolder, TokenMetadata, TokenResult, UpdateTrackingInfo,
    WebsiteLink,
};

// API parsing types from api modules (now in crate::apis)
pub use crate::apis::dexscreener::types::DexScreenerPool;
pub use crate::apis::geckoterminal::types::GeckoTerminalPool;
pub use crate::apis::rugcheck::types::RugcheckInfo;

// Re-export common types from new modules
pub use priorities::Priority;

// Re-export store APIs
pub use store::{
    answered_not_listed, dexscreener_cache_metrics, dexscreener_cache_size,
    geckoterminal_cache_metrics, geckoterminal_cache_size, get_cached_token,
    get_token_snapshot_async, invalidate_token_snapshot, refresh_token_snapshot,
    rugcheck_cache_metrics, rugcheck_cache_size, store_token_snapshot, CacheMetrics,
};

// Re-export pools APIs
pub use pools::{
    cache_metrics as pool_cache_metrics, calculate_pool_metric, choose_canonical_pool,
    clear_cache as clear_pool_cache, extract_dex_label, extract_pool_liquidity,
    fetch_immediate as fetch_token_pools_immediate, get_snapshot as get_token_pools_snapshot,
    get_snapshot_allow_stale as get_token_pools_snapshot_allow_stale,
    has_fresh_snapshot as has_fresh_token_pools_snapshot, merge_pool_info,
    prefetch as prefetch_token_pools,
};

// Re-export decimals API
pub use decimals::{
    cache as cache_decimals, clear_all_cache as clear_all_decimals_cache,
    clear_cache as clear_decimals_cache, get as get_decimals, get_cached as get_cached_decimals,
    get_token_decimals_from_chain, is_valid as decimals_are_valid, MAX_DECIMALS,
};

// Re-export updates API
pub use updates::{MarketFetchFailure, UpdateResult};

// Re-export search API
pub use search::{search_tokens, SearchResults, TokenSearchResult};

// Re-export favorites API
pub use favorites::{
    add_favorite_async, get_favorite_async, get_favorites_async, get_favorites_count_async,
    is_favorite_async, remove_favorite_async, update_favorite_async, AddFavoriteRequest,
    FavoriteToken, UpdateFavoriteRequest,
};

// ============================================================================
// PUBLIC FORCE UPDATE API
// ============================================================================

/// Request immediate update for a token (bypasses normal scheduling)
///
/// This function provides on-demand token data refresh for use cases like
/// viewing token details where user expects fresh data immediately.
///
/// Fetches from ALL sources in parallel:
/// - DexScreener (market data)
/// - GeckoTerminal (market data)
/// - Rugcheck (security data)
///
/// # Arguments
/// * `chain` - The chain the token lives on
/// * `mint` - Token address to update
/// * `lane` - Who waits on the GeckoTerminal request: `Interactive` for a dashboard or tool
///   request, which waits out a rate-limit penalty; `Background` for work that retries on
///   its own cadence, which is deferred by the penalty
///
/// # Returns
/// UpdateResult with success/failure details from each data source
///
/// # Example
/// ```no_run
/// # async fn example(chain: screenerbot::chains::ChainId) {
/// use screenerbot::apis::geckoterminal::RequestLane;
/// let update =
///     screenerbot::tokens::request_immediate_update(chain, "TokenMintAddress", RequestLane::Interactive);
/// match update.await {
///     Ok(result) if result.is_success() => println!("Updated successfully"),
///     Ok(result) => println!("Update failed: {:?}", result.failures),
///     Err(e) => println!("Error: {e}"),
/// }
/// # }
/// ```
pub async fn request_immediate_update(
    chain: ChainId,
    mint: &str,
    lane: RequestLane,
) -> TokenResult<UpdateResult> {
    // Every caller (dashboard refresh, agent tools, position pricing) funnels
    // through here, so a value that is not an address is refused before any
    // external provider sees it.
    if crate::chains::adapter_for(chain)
        .validate_address(mint)
        .is_err()
    {
        return Err(Error::InvalidMint {
            value: mint.to_owned(),
        });
    }

    let db = database::require_database(chain)?;

    updates::force_update_token(mint, db, service::rate_budget(chain), lane).await
}

/// Ensure a token is available with its market data, fetching it on demand if missing.
///
/// Manual trades and the token-details view reach tokens that aren't tracked by the
/// pool service, that failed filtering, or that nothing has stored yet (a Featured or
/// search result opened right after boot). A token with market data resolves at once.
/// Otherwise this stamps the token row (decimals fetched from chain), runs an immediate
/// fetch from every source, which stores their market rows, and assembles it again.
/// `lane` is the caller's [`RequestLane`] for that fetch: interactive when a person waits on
/// the answer, background for automated callers.
///
/// Returns the assembled [`Token`] or an error if the token still has no market data
/// (in which case it cannot be priced or swapped anyway). A value that is not an
/// address is refused before anything is stored.
pub async fn ensure_token_available(
    chain: ChainId,
    mint: &str,
    lane: RequestLane,
) -> TokenResult<Token> {
    if crate::chains::adapter_for(chain)
        .validate_address(mint)
        .is_err()
    {
        return Err(Error::InvalidMint {
            value: mint.to_owned(),
        });
    }

    // Fast path: token already known (discovered, has market data) — covers
    // not-pool-tracked and filter-failed tokens shown in the dashboard.
    let db = database::require_database(chain)?;
    if let Some(token) = store::get_token_snapshot_async(chain, mint).await? {
        return Ok(token);
    }

    crate::logger::info(
        crate::logger::LogTag::Tokens,
        &format!("Token {mint} has no market data yet, fetching it on demand"),
    );

    // Stamp a metadata row so the token is persisted, fetching decimals from chain.
    let decimals = decimals::get_token_decimals_from_chain(chain, mint)
        .await
        .ok();
    let _ = db.upsert_token(mint, None, None, decimals);

    // Best-effort: pull market/security data from APIs (failure is non-fatal).
    if let Err(e) = request_immediate_update(chain, mint, lane).await {
        crate::logger::warning(
            crate::logger::LogTag::Tokens,
            &format!("On-demand market fetch for {mint} failed: {e}"),
        );
    }

    // Retry assembly now that market data may exist.
    store::get_token_snapshot_async(chain, mint)
        .await?
        .ok_or_else(|| Error::NoMarketData {
            mint: mint.to_owned(),
        })
}

/// The token a copy buy trades, and whether its market data is still missing.
pub struct CopyToken {
    /// The assembled token the swap path reads identity and decimals from.
    pub token: Token,
    /// True when the token has no market data yet. The caller starts
    /// [`copy_bootstrap::spawn_after_copy_buy`] once the buy is out.
    pub minimal: bool,
}

/// Resolve the token a copy buy trades without waiting on any market-data provider.
///
/// A copy buy mirrors a trade that already happened on chain, so its token need not be
/// listed anywhere yet: the target paid `reference_price_native` moments ago, which is a
/// better entry reference than an absent or stale aggregator answer. A token with market
/// data resolves to its full snapshot. Otherwise this stamps the token row with its
/// decimals — from the decimals cache, the store, the Pump.fun program default or one
/// chain read, in that order — and returns the minimal entry, priced from
/// `reference_price_native` when it is a usable price. It never fetches market data: the
/// caller starts [`copy_bootstrap::spawn_after_copy_buy`] once the buy is out.
pub async fn ensure_copy_token_available(
    chain: ChainId,
    mint: &str,
    reference_price_native: Option<f64>,
) -> TokenResult<CopyToken> {
    if crate::chains::adapter_for(chain)
        .validate_address(mint)
        .is_err()
    {
        return Err(Error::InvalidMint {
            value: mint.to_owned(),
        });
    }

    let db = database::require_database(chain)?;
    if let Some(token) = store::get_token_snapshot_async(chain, mint).await? {
        return Ok(CopyToken {
            token,
            minimal: false,
        });
    }

    let mut token = stamp_minimal_token(chain, mint, &db).await?;
    if let Some(price) = reference_price_native.filter(|price| price.is_finite() && *price > 0.0) {
        token.price_sol = price;
        token.price_native = price.to_string();
    }
    crate::logger::info(
        crate::logger::LogTag::Tokens,
        &format!("Copy buy on {mint}: no market data yet, opening on a minimal token entry"),
    );
    Ok(CopyToken {
        token,
        minimal: true,
    })
}

/// Resolve the token a trade closes or opens without requiring market data.
///
/// An exit is sized from the wallet balance and the routers read the mint, so a
/// position can be sold even while no market provider lists its token. A copy
/// buy stamps only the minimal row, and the full-snapshot lookup that a priced
/// trade uses answers `None` for exactly those positions — which aborted a live
/// sell. This resolves the full snapshot when the market knows the token, and
/// otherwise returns the minimal entry, stamping the row (decimals included)
/// when it is missing. It never fetches market data, so it never waits on a
/// provider.
pub async fn ensure_trade_token_available(chain: ChainId, mint: &str) -> TokenResult<Token> {
    if crate::chains::adapter_for(chain)
        .validate_address(mint)
        .is_err()
    {
        return Err(Error::InvalidMint {
            value: mint.to_owned(),
        });
    }

    let db = database::require_database(chain)?;
    if let Some(token) = store::get_token_snapshot_async(chain, mint).await? {
        return Ok(token);
    }

    // No market data. A row whose decimals are already known is used as is;
    // otherwise stamp what is missing (`upsert_token` keeps an existing
    // symbol, name and decimals).
    if let Some(token) = db.get_minimal_token(mint)? {
        if token.decimals.is_some() {
            return Ok(token);
        }
    }
    let token = stamp_minimal_token(chain, mint, &db).await?;
    crate::logger::info(
        crate::logger::LogTag::Tokens,
        &format!("Trade on {mint}: no market data yet, opening on a minimal token entry"),
    );
    Ok(token)
}

/// Stamp the minimal row for a token no market provider lists, resolving its
/// decimals first, and return the assembled minimal entry.
async fn stamp_minimal_token(
    chain: ChainId,
    mint: &str,
    db: &database::TokenDatabase,
) -> TokenResult<Token> {
    let decimals = copy_token_decimals(chain, mint, db).await;
    db.upsert_token(mint, None, None, decimals)?;
    db.get_minimal_token(mint)?.ok_or_else(|| {
        Error::Internal(crate::errors::InternalError::InvariantViolation {
            message: format!("token row for {mint} vanished right after it was stamped"),
        })
    })
}

/// Resolve a token's decimals on the copy buy's critical path, cheapest source first:
/// the decimals cache, the store, the Pump.fun program's fixed 6, then one chain read.
async fn copy_token_decimals(
    chain: ChainId,
    mint: &str,
    db: &database::TokenDatabase,
) -> Option<u8> {
    if let Some(decimals) = decimals::get_cached(chain, mint).filter(|value| decimals::is_valid(*value))
    {
        return Some(decimals);
    }
    if let Ok(Some(metadata)) = db.get_token(mint) {
        if let Some(decimals) = metadata
            .decimals
            .filter(|value| decimals::is_valid(*value))
        {
            return Some(decimals);
        }
    }
    // Every Pump.fun mint uses 6 decimals; reading the mint account would cost an RPC
    // round trip on the buy's critical path.
    if mint.ends_with("pump") {
        decimals::cache(chain, mint, 6);
        return Some(6);
    }
    let decimals = decimals::get_token_decimals_from_chain(chain, mint)
        .await
        .ok()?;
    if decimals::is_valid(decimals) {
        decimals::cache(chain, mint, decimals);
        Some(decimals)
    } else {
        None
    }
}

#[cfg(test)]
mod copy_token_tests {
    use super::*;
    use std::sync::Arc;

    const NEW_TOKEN: &str = "7r9qY7Dztng3bWgzR9V6XCxQaGGGFdVy7Js5f6cj9u4a";
    const NEW_PUMP_TOKEN: &str = "7WXyrPaFndKRx9JnurcEmNDWtZU7Ra6KDe9DHQ5Cpump";

    fn store() -> (tempfile::TempDir, Arc<TokenDatabase>) {
        let directory = tempfile::tempdir().expect("temp dir");
        // `get_full_token` reads the preferred market source from the config. A missing
        // path loads the defaults, so the test never touches the machine's live config.
        let _ = crate::config::load_config_from_path(
            &directory
                .path()
                .join("missing-config.toml")
                .to_string_lossy(),
        );
        let path = directory.path().join("tokens.db");
        let db = Arc::new(
            TokenDatabase::new(&path.to_string_lossy(), ChainId::Solana)
                .expect("open tokens database"),
        );
        install_database(Arc::clone(&db));
        (directory, db)
    }

    /// The case that aborted Decu's copy buys: the target bought a token neither market
    /// provider lists yet, so the store has no market rows and no price. A copy buy must
    /// still open, on a minimal token entry priced from the target trade.
    #[tokio::test]
    async fn a_copy_buy_opens_a_token_the_market_does_not_list_yet() {
        let (_directory, db) = store();
        db.upsert_token(NEW_TOKEN, None, None, Some(6))
            .expect("stamp token");

        assert!(
            db.get_full_token(NEW_TOKEN).expect("read token").is_none(),
            "the fixture must have no market data at all"
        );

        let resolved = ensure_copy_token_available(ChainId::Solana, NEW_TOKEN, Some(5.0e-8))
            .await
            .expect("missing market data must not refuse a copy buy");

        assert!(resolved.minimal);
        assert_eq!(resolved.token.mint, NEW_TOKEN);
        assert_eq!(resolved.token.decimals, Some(6));
        assert_eq!(resolved.token.data_source, DataSource::Unknown);
        assert_eq!(resolved.token.price_native, 5.0e-8f64.to_string());
        assert!((resolved.token.price_sol - 5.0e-8).abs() < f64::EPSILON);

        // A brand-new Pump.fun token defaults to its program's 6 decimals without a
        // chain read, so the buy path never waits on RPC for decimals.
        let pump = ensure_copy_token_available(ChainId::Solana, NEW_PUMP_TOKEN, None)
            .await
            .expect("a brand-new pump token resolves");
        assert!(pump.minimal);
        assert_eq!(pump.token.decimals, Some(6));

        uninstall_databases();
    }

    /// The case that aborted Decu's live sell: the position's token only ever got
    /// the minimal row a copy buy stamps, so `get_full_token` answers None. An
    /// exit must still resolve the token: the sale is sized from the wallet
    /// balance and the routers read the mint, never the market data.
    #[tokio::test]
    async fn an_exit_resolves_a_token_the_market_does_not_list_yet() {
        let (_directory, db) = store();
        db.upsert_token(NEW_TOKEN, None, None, Some(6))
            .expect("stamp token");
        assert!(
            db.get_full_token(NEW_TOKEN).expect("read token").is_none(),
            "the fixture must have no market data at all"
        );

        let token = ensure_trade_token_available(ChainId::Solana, NEW_TOKEN)
            .await
            .expect("missing market data must not refuse an exit");
        assert_eq!(token.mint, NEW_TOKEN);
        assert_eq!(token.decimals, Some(6));
        assert_eq!(token.data_source, DataSource::Unknown);

        // A restored position may name a mint with no row at all; the exit
        // stamps it on demand instead of refusing.
        let stamped = ensure_trade_token_available(ChainId::Solana, NEW_PUMP_TOKEN)
            .await
            .expect("a missing row is stamped for the exit");
        assert_eq!(stamped.mint, NEW_PUMP_TOKEN);
        assert_eq!(stamped.decimals, Some(6));

        uninstall_databases();
    }
}
