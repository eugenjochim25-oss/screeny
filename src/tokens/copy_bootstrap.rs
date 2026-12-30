// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! What a copy buy leaves for later: identity and market data for a token that was
//! traded before any provider listed it.
//!
//! The buy itself never waits on a provider. Once it is out, this task warms the pool
//! snapshot the position's stop-loss and P&L read, fills in name and symbol from the
//! chain, asks the market providers on the background lane (where a GeckoTerminal 429
//! defers instead of blocking), and refreshes the assembled snapshot.

use crate::apis::geckoterminal::RequestLane;
use crate::chains::ChainId;
use crate::logger::{self, LogTag};

/// Start the background enrichment for a token a copy buy just opened.
///
/// Returns at once; the spawned task logs and drops every failure, because the next
/// update attempt comes from the regular loops or the next copy signal.
pub fn spawn_after_copy_buy(chain: ChainId, mint: &str) {
    let mint = mint.to_owned();
    tokio::spawn(async move {
        enrich(chain, &mint).await;
    });
}

async fn enrich(chain: ChainId, mint: &str) {
    // Pool data first: the position's stop-loss, trailing stop and P&L read the
    // on-chain pool price every 500 ms. This works in pure copy mode because the mint
    // is held, and the prefetch makes the first price available immediately.
    crate::tokens::prefetch_token_pools(chain, &[mint.to_owned()]).await;

    // Identity from the chain — Metaplex metadata over RPC, no market provider.
    enrich_identity(chain, mint).await;

    // Market data from the providers. The background lane lets a GeckoTerminal 429
    // defer the request instead of making anyone wait out the penalty.
    if let Err(error) =
        crate::tokens::request_immediate_update(chain, mint, RequestLane::Background).await
    {
        logger::debug(
            LogTag::Tokens,
            &format!("Post-copy market fetch for {mint} deferred: {error}"),
        );
    }

    // Rebuild the snapshot so the dashboard and later reads see what arrived.
    if let Err(error) = crate::tokens::refresh_token_snapshot(chain, mint).await {
        logger::debug(
            LogTag::Tokens,
            &format!("Post-copy snapshot refresh for {mint} failed: {error}"),
        );
    }
}

/// Fill in name, symbol and decimals from the mint account and its Metaplex metadata.
async fn enrich_identity(chain: ChainId, mint: &str) {
    let lookups = match crate::chains::solana::access::chain_access()
        .mints(&[mint.to_owned()], true)
        .await
    {
        Ok(lookups) => lookups,
        Err(error) => {
            logger::debug(
                LogTag::Tokens,
                &format!("Post-copy identity read for {mint} failed: {error}"),
            );
            return;
        }
    };
    let Some(facts) = lookups.into_iter().find_map(|lookup| lookup.into_facts()) else {
        return;
    };
    let symbol = facts
        .metadata
        .as_ref()
        .map(|metadata| metadata.symbol.trim())
        .filter(|symbol| !symbol.is_empty());
    let name = facts
        .metadata
        .as_ref()
        .map(|metadata| metadata.name.trim())
        .filter(|name| !name.is_empty());
    let decimals = crate::tokens::decimals_are_valid(facts.decimals).then_some(facts.decimals);
    if symbol.is_none() && name.is_none() && decimals.is_none() {
        return;
    }
    let Some(db) = crate::tokens::database::database(chain) else {
        return;
    };
    if let Err(error) = db.upsert_token(mint, symbol, name, decimals) {
        logger::debug(
            LogTag::Tokens,
            &format!("Post-copy identity write for {mint} failed: {error}"),
        );
    }
}
