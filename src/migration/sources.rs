// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Data acquisition for the migration screener.
//!
//! Everything in this module is intentionally free of filter decisions. It only
//! fetches and normalises provider payloads:
//!
//! * DexScreener  -> socials, prices, Pump.fun / PumpSwap pair timestamps
//! * Rugcheck     -> holders, authorities, LP lock, post-migration SOL liquidity
//! * Dexploit     -> optional near-graduation discovery (+ actor metrics)
//! * Solana RPC   -> bonding-curve reserves and top-holder acquisition heuristics
//!
//! Providers differ in field presence and numeric types, so raw JSON is parsed
//! defensively. Missing data stays `None`; it is never defaulted to zero (zero
//! would make a mandatory filter look passed).

use std::collections::{HashMap, HashSet};
use std::str::FromStr;

use serde_json::Value;

use super::model::{HolderSnapshot, SocialLinkView, TopHolderAccount};
use crate::chains::access::Capability;
use crate::chains::solana::access::own_rpc_client;
use crate::chains::solana::constants::PUMP_FUN_AMM_PROGRAM_ID;
use crate::chains::solana::pools::layouts::pumpfun_amm::PumpAmmPoolState;
use crate::chains::solana::pools::layouts::pumpfun_legacy::BondingCurve;
use crate::chains::solana::rpc::{RpcClientMethods, SignatureInfo};
use crate::chains::solana::solana_sdk::pubkey::Pubkey;
use crate::chains::solana::solana_sdk::signature::Signature;
use crate::chains::solana::swaps::direct::venues::pumpfun_legacy::bonding_curve_address;

/// WSOL mint. PumpSwap markets quote either directly in wrapped SOL or a stable
/// coin; the migration filters need the SOL-quoted pool.
const WSOL_MINT: &str = "So11111111111111111111111111111111111111112";

fn to_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.parse::<f64>().ok(),
        _ => None,
    }
}

fn to_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(n) => n
            .as_u64()
            .or_else(|| n.as_f64().filter(|v| *v >= 0.0).map(|v| v as u64)),
        Value::String(s) => s.parse::<u64>().ok(),
        _ => None,
    }
}

fn to_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64().or_else(|| n.as_u64().map(|v| v as i64)),
        Value::String(s) => s.parse::<i64>().ok(),
        _ => None,
    }
}

fn to_i64_secs(value: &Value) -> Option<i64> {
    let raw = to_i64(value)?;
    // Providers use seconds; accept milliseconds defensively.
    Some(if raw > 10_000_000_000 { raw / 1000 } else { raw })
}

fn nonempty_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

// ---------------------------------------------------------------------------
// DexScreener
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct DexInfo {
    pub name: Option<String>,
    pub symbol: Option<String>,
    pub image_url: Option<String>,
    pub socials: Vec<SocialLinkView>,
    pub social_count: u32,
    pub price_usd: Option<f64>,
    pub liquidity_usd: Option<f64>,
    pub market_cap_usd: Option<f64>,
    /// Earliest pump.fun pair creation time (fallback: earliest pair). Seconds.
    pub created_at: Option<i64>,
    /// Earliest PumpSwap pair creation time. Seconds; presence confirms migration.
    pub migrated_at: Option<i64>,
    pub pool_address: Option<String>,
}

/// Fetch all Solana pairs for a mint and reduce them to the fields the screener
/// needs. `Ok(None)` means DexScreener answered without any pair for the mint.
pub async fn fetch_dexscreener(
    client: &reqwest::Client,
    mint: &str,
) -> Result<Option<DexInfo>, String> {
    let url = format!("https://api.dexscreener.com/latest/dex/tokens/{mint}");
    let response = client
        .get(&url)
        .send()
        .await
        .map_err(|error| format!("DexScreener-Anfrage fehlgeschlagen: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("DexScreener hat HTTP {} zurückgegeben", response.status()));
    }
    let body: Value = response
        .json()
        .await
        .map_err(|error| format!("DexScreener-Antwort war kein JSON: {error}"))?;
    let pairs = body
        .get("pairs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if pairs.is_empty() {
        return Ok(None);
    }

    let mut out = DexInfo::default();
    let mut pumpfun_created: Option<i64> = None;
    let mut pumpswap_created: Option<i64> = None;
    let mut any_created: Option<i64> = None;
    let mut chosen: Option<&Value> = None;

    for pair in &pairs {
        // The response can contain pairs on other chains for bridged tokens.
        if pair.get("chainId").and_then(Value::as_str) != Some("solana") {
            continue;
        }
        let base_matches = pair
            .get("baseToken")
            .and_then(|base| base.get("address"))
            .and_then(Value::as_str)
            == Some(mint);
        if !base_matches {
            continue;
        }
        let dex_id = pair.get("dexId").and_then(Value::as_str).unwrap_or_default();
        let created = pair
            .get("pairCreatedAt")
            .and_then(to_i64_secs);
        if created.is_some() {
            any_created = match any_created {
                Some(existing) => Some(existing.min(created.unwrap())),
                None => created,
            };
        }
        if dex_id.eq_ignore_ascii_case("pumpfun") {
            pumpfun_created = match pumpfun_created {
                Some(existing) => Some(existing.min(created.unwrap_or(existing))),
                None => created,
            };
        }
        if dex_id.eq_ignore_ascii_case("pumpswap") {
            pumpswap_created = match pumpswap_created {
                Some(existing) => Some(existing.min(created.unwrap_or(existing))),
                None => created,
            };
            if out.pool_address.is_none() {
                out.pool_address = pair
                    .get("pairAddress")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
            }
            chosen = Some(pair);
        } else if chosen.is_none() {
            chosen = Some(pair);
        }
    }

    out.created_at = pumpfun_created.or(any_created);
    out.migrated_at = pumpswap_created;
    if let Some(pair) = chosen {
        let base = pair.get("baseToken");
        out.name = nonempty_string(base.and_then(|b| b.get("name")));
        out.symbol = nonempty_string(base.and_then(|b| b.get("symbol")));
        out.price_usd = pair.get("priceUsd").and_then(to_f64);
        out.liquidity_usd = pair
            .get("liquidity")
            .and_then(|liquidity| liquidity.get("usd"))
            .and_then(to_f64);
        out.market_cap_usd = pair.get("marketCap").and_then(to_f64);
        out.image_url = pair
            .get("info")
            .and_then(|info| info.get("imageUrl"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        if let Some(socials) = pair
            .get("info")
            .and_then(|info| info.get("socials"))
            .and_then(Value::as_array)
        {
            for social in socials {
                let url = social
                    .get("url")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|url| !url.is_empty());
                let Some(url) = url else { continue };
                let kind = social
                    .get("type")
                    .or_else(|| social.get("platform"))
                    .and_then(Value::as_str)
                    .unwrap_or("website")
                    .to_ascii_lowercase();
                if !out.socials.iter().any(|link| link.url == url) {
                    out.socials.push(SocialLinkView {
                        kind,
                        url: url.to_owned(),
                    });
                }
            }
        }
    }
    out.social_count = count_socials(&out.socials);
    Ok(Some(out))
}

/// Count only X (Twitter) links. The migration quality filter explicitly
/// ignores Telegram, Discord, websites and every other social platform.
///
/// The provider's `kind` is preferred, with an x.com/twitter.com URL check as a
/// fallback for feeds that classify an X link as a generic website.
pub fn is_x_social(link: &SocialLinkView) -> bool {
    let kind = link.kind.to_ascii_lowercase();
    if kind == "x" || kind.contains("twitter") || kind == "x.com" {
        return true;
    }
    let url = link.url.trim().to_ascii_lowercase();
    let host = url
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(url.as_str())
        .split(|c| c == '/' || c == '?' || c == '#')
        .next()
        .unwrap_or("");
    host == "x.com"
        || host.ends_with(".x.com")
        || host == "twitter.com"
        || host.ends_with(".twitter.com")
}

pub fn count_socials(socials: &[SocialLinkView]) -> u32 {
    socials.iter().filter(|link| is_x_social(link)).count() as u32
}

// ---------------------------------------------------------------------------
// Rugcheck
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct RugInfo {
    pub holders: HolderSnapshot,
    pub creator: Option<String>,
    pub dev_holding_pct: Option<f64>,
    pub top1_holder_pct: Option<f64>,
    pub top10_holders_pct: Option<f64>,
    pub unique_holders: Option<u32>,
    pub mint_authority_revoked: Option<bool>,
    pub freeze_authority_revoked: Option<bool>,
    pub lp_locked_pct: Option<f64>,
    /// SOL quote reserve of the confirmed PumpSwap pool. `None` before migration.
    pub liquidity_sol: Option<f64>,
    pub pool_address: Option<String>,
}

fn authority_revoked(report: &Value, key: &str) -> Option<bool> {
    if let Some(value) = report.get(key) {
        return Some(value.is_null());
    }
    if let Some(value) = report.get("token").and_then(|token| token.get(key)) {
        return Some(value.is_null());
    }
    None
}

/// Parse a Rugcheck token report. `Ok(None)` means the report was not available
/// (for example Rugcheck has not indexed the token yet).
pub async fn fetch_rugcheck(
    client: &reqwest::Client,
    mint: &str,
) -> Result<Option<RugInfo>, String> {
    let url = format!("https://api.rugcheck.xyz/v1/tokens/{mint}/report");
    let response = client
        .get(&url)
        .send()
        .await
        .map_err(|error| format!("Rugcheck-Anfrage fehlgeschlagen: {error}"))?;
    if response.status().as_u16() == 404 {
        return Ok(None);
    }
    if !response.status().is_success() {
        return Err(format!("Rugcheck hat HTTP {} zurückgegeben", response.status()));
    }
    let report: Value = response
        .json()
        .await
        .map_err(|error| format!("Rugcheck-Antwort war kein JSON: {error}"))?;
    if report.get("mint").and_then(Value::as_str).is_none() {
        return Ok(None);
    }
    Ok(Some(parse_rugcheck_report(&report)))
}

/// Pure parser, public for unit tests. All exclusions happen here so both the
/// dashboard and local sniper heuristic see exactly the same holder set.
pub fn parse_rugcheck_report(report: &Value) -> RugInfo {
    let mut out = RugInfo {
        creator: nonempty_string(report.get("creator")),
        mint_authority_revoked: authority_revoked(report, "mintAuthority"),
        freeze_authority_revoked: authority_revoked(report, "freezeAuthority"),
        ..RugInfo::default()
    };

    let supply_raw = report
        .get("token")
        .and_then(|token| token.get("supply"))
        .and_then(to_u64)
        .or_else(|| report.get("supply").and_then(to_u64));
    let supply = supply_raw.map(|v| v as f64);

    // --- Vault exclusion set ------------------------------------------------
    // Curve/pool vaults sit in the top holder list but are infrastructure, not
    // users. They must never count toward top1/top10 or unique holders.
    let mut excluded: HashSet<String> = HashSet::new();
    if let Some(known) = report.get("knownAccounts").and_then(Value::as_object) {
        for (address, meta) in known {
            if meta.get("type").and_then(Value::as_str) == Some("AMM") {
                excluded.insert(address.clone());
            }
        }
    }
    let mut market_pubkeys: Vec<String> = Vec::new();
    let markets = report
        .get("markets")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for market in &markets {
        if let Some(pubkey) = market.get("pubkey").and_then(Value::as_str) {
            excluded.insert(pubkey.to_owned());
            market_pubkeys.push(pubkey.to_owned());
        }
        for field in ["liquidityAAccount", "liquidityBAccount"] {
            for key in ["address", "pubkey"] {
                if let Some(address) = market
                    .get(field)
                    .and_then(|account| account.get(key))
                    .and_then(Value::as_str)
                {
                    excluded.insert(address.to_owned());
                }
            }
        }
    }

    // --- Pool market (PumpSwap only) ---------------------------------------
    // Prefer pump_fun_amm. A pump_fun market describes the bonding curve and has
    // no real LP of its own, so it cannot satisfy the post-migration checks.
    let amm_market = markets
        .iter()
        .find(|market| market.get("marketType").and_then(Value::as_str) == Some("pump_fun_amm"))
        .or_else(|| {
            markets
                .iter()
                .find(|market| market.get("marketType").and_then(Value::as_str) == Some("pump_fun"))
        });
    if let Some(market) = amm_market {
        let market_type = market.get("marketType").and_then(Value::as_str).unwrap_or_default();
        if let Some(lp) = market.get("lp") {
            out.lp_locked_pct = lp.get("lpLockedPct").and_then(to_f64);
            if market_type == "pump_fun_amm" {
                out.liquidity_sol = lp
                    .get("quote")
                    .and_then(to_f64)
                    .filter(|quote| *quote > 0.0)
                    .or_else(|| {
                        // Fallback: the WSOL side's vault balance.
                        let (account, decimals) = if market
                            .get("mintB")
                            .and_then(Value::as_str)
                            == Some(WSOL_MINT)
                        {
                            (market.get("liquidityBAccount"), 9u32)
                        } else if market.get("mintA").and_then(Value::as_str) == Some(WSOL_MINT) {
                            (market.get("liquidityAAccount"), 9u32)
                        } else {
                            (None, 0)
                        };
                        account
                            .and_then(|account| account.get("amount"))
                            .and_then(to_u64)
                            .filter(|_| decimals == 9)
                            .map(|raw| raw as f64 / 1_000_000_000.0)
                    });
            }
        }
        if market_type == "pump_fun_amm" {
            out.pool_address = market
                .get("pubkey")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
        }
    }

    // --- Top holders --------------------------------------------------------
    let mut holders: Vec<TopHolderAccount> = Vec::new();
    let mut excluded_vaults = 0u32;
    let mut total_holders = report.get("totalHolders").and_then(to_u64).map(|v| v as u32);
    if let Some(list) = report.get("topHolders").and_then(Value::as_array) {
        for holder in list {
            let address = holder.get("address").and_then(Value::as_str).unwrap_or_default();
            let owner = holder.get("owner").and_then(Value::as_str).unwrap_or(address);
            let pct = holder.get("pct").and_then(to_f64);
            let is_vault = excluded.contains(address)
                || excluded.contains(owner)
                || market_pubkeys.iter().any(|pool| pool == owner);
            if is_vault {
                excluded_vaults += 1;
                continue;
            }
            if let Some(pct) = pct {
                holders.push(TopHolderAccount {
                    token_account: address.to_owned(),
                    owner: owner.to_owned(),
                    pct,
                    insider: holder.get("insider").and_then(Value::as_bool).unwrap_or(false),
                });
            }
        }
    }
    holders.sort_by(|a, b| b.pct.partial_cmp(&a.pct).unwrap_or(std::cmp::Ordering::Equal));
    out.top1_holder_pct = holders.first().map(|holder| holder.pct);
    out.top10_holders_pct = if holders.is_empty() {
        None
    } else {
        Some(holders.iter().take(10).map(|holder| holder.pct).sum())
    };
    if let Some(total) = total_holders.as_mut() {
        // `totalHolders` counts token accounts, including curve/pool vaults.
        // Removing the vaults found in the top list yields a closer estimate of
        // the distinct wallet count.
        *total = total.saturating_sub(excluded_vaults);
    }
    out.unique_holders = total_holders;

    // --- Dev / insider network holdings -------------------------------------
    if let Some(supply) = supply.filter(|value| *value > 0.0) {
        if let Some(balance) = report.get("creatorBalance").and_then(to_u64) {
            out.dev_holding_pct = Some(balance as f64 / supply * 100.0);
        }
        let mut networks: Option<f64> = None;
        if let Some(list) = report.get("insiderNetworks").and_then(Value::as_array) {
            for network in list {
                if let Some(holding) = network.get("currentHolding").and_then(to_u64) {
                    let pct = holding as f64 / supply * 100.0;
                    networks = Some(networks.unwrap_or(0.0) + pct);
                }
            }
        }
        out.holders.insider_networks_pct = networks.map(|value| value.min(100.0));
    }
    out.holders.top_holders = holders;
    out.holders.excluded_vaults = excluded_vaults;
    out.holders.total_holders = total_holders;
    out
}

// ---------------------------------------------------------------------------
// PumpSwap pool (direct on-chain measurement)
// ---------------------------------------------------------------------------

/// Confirmed pool measurements for the post-migration liquidity and LP checks.
/// Both values are independent: a token may have a readable quote vault while
/// the LP mint supply lookup failed. `None` therefore means "not confirmed"
/// and the filter engine keeps the corresponding check pending.
#[derive(Debug, Clone, Default)]
pub struct PumpSwapPoolInfo {
    pub liquidity_sol: Option<f64>,
    pub lp_burned_pct: Option<f64>,
}

/// Burned share of the pool's original LP supply in percent. The Pump.fun
/// migration burns LP tokens, so the current SPL mint supply is normally lower
/// than the pool's `lp_supply` snapshot. A higher current supply means the
/// account is not a migration pool we understand; in that case nothing is
/// confirmed instead of reporting a negative burn share.
fn lp_burned_pct(lp_supply: u64, current_mint_supply: u64) -> Option<f64> {
    if lp_supply == 0 || current_mint_supply > lp_supply {
        return None;
    }
    Some(((lp_supply - current_mint_supply) as f64 / lp_supply as f64 * 100.0).clamp(0.0, 100.0))
}

/// Effective quote liquidity of a PumpSwap pool. The on-chain programme adds
/// the signed `virtual_quote_reserves` to the real quote vault; only a positive
/// result is a meaningful SOL liquidity measurement.
fn effective_liquidity_sol(quote_vault_ui: f64, virtual_quote_reserves: i128) -> Option<f64> {
    let effective = quote_vault_ui + (virtual_quote_reserves as f64 / 1_000_000_000.0);
    (effective.is_finite() && effective > 0.0).then_some(effective)
}

/// Read and verify the PumpSwap pool directly from Solana RPC.
///
/// This is the only source allowed to fill `liquidity_sol` and
/// `lp_locked_pct` for migrated tokens. A wrong program owner, a non-WSOL
/// quote mint, a mismatched base mint, an unknown account or an RPC failure all
/// resolve to `Ok(None)`/`None` and therefore leave the filters pending — they
/// never fall back to Rugcheck or to a default of zero.
pub async fn fetch_pumpswap_pool(
    pool_address: &str,
    mint: &str,
) -> Result<Option<PumpSwapPoolInfo>, String> {
    let client = own_rpc_client(Capability::WatchOtherWallets).map_err(|e| e.to_string())?;
    let pool = Pubkey::from_str(pool_address)
        .map_err(|e| format!("Ungültige PumpSwap-Pooladresse {pool_address}: {e}"))?;
    let expected_mint = Pubkey::from_str(mint).map_err(|e| format!("Ungültige Mint {mint}: {e}"))?;
    let wsol = Pubkey::from_str(WSOL_MINT).map_err(|e| e.to_string())?;

    let Some(account) = client
        .get_account(&pool)
        .await
        .map_err(|e| format!("RPC-Abruf des PumpSwap-Pools fehlgeschlagen: {e}"))?
    else {
        return Ok(None);
    };
    if account.owner.to_string() != PUMP_FUN_AMM_PROGRAM_ID {
        return Ok(None);
    }
    let Some(state) = PumpAmmPoolState::decode(pool, &account.data) else {
        return Ok(None);
    };
    if state.base_mint != expected_mint || state.quote_mint != wsol {
        return Ok(None);
    }

    let quote_balance = client
        .get_token_account_balance(&state.quote_token_account.to_string())
        .await
        .map_err(|e| format!("RPC-Abruf des PumpSwap-Quote-Vaults fehlgeschlagen: {e}"))?;
    let liquidity_sol = effective_liquidity_sol(quote_balance, state.virtual_quote_reserves);

    let lp_burned_pct = if state.lp_supply > 0 {
        match client.get_token_supply(&state.lp_mint).await {
            Ok(supply) => supply
                .amount
                .parse::<u64>()
                .ok()
                .and_then(|current| lp_burned_pct(state.lp_supply, current)),
            // A failed LP lookup must not invalidate the quote vault reading;
            // the LP check stays pending while liquidity may be confirmed.
            Err(_) => None,
        }
    } else {
        None
    };

    Ok(Some(PumpSwapPoolInfo {
        liquidity_sol,
        lp_burned_pct,
    }))
}

/// Read the creator's current token balance and the mint supply via RPC.
///
/// Used by the lightweight pre-graduation watches. Any missing account or RPC
/// error returns `Err`; the caller simply keeps the watch but records no sample.
pub async fn fetch_creator_dev_holding(creator: &str, mint: &str) -> Result<Option<f64>, String> {
    let client = own_rpc_client(Capability::WatchOtherWallets).map_err(|e| e.to_string())?;
    let mint_key = Pubkey::from_str(mint).map_err(|e| format!("Ungültige Mint {mint}: {e}"))?;
    Pubkey::from_str(creator).map_err(|e| format!("Ungültige Creator-Adresse {creator}: {e}"))?;
    let supply = client
        .get_token_supply(&mint_key)
        .await
        .map_err(|e| format!("RPC-Abruf des Token-Supplys fehlgeschlagen: {e}"))?;
    let Ok(raw_supply) = supply.amount.parse::<u64>() else {
        return Ok(None);
    };
    if raw_supply == 0 {
        return Ok(None);
    }
    let raw_balance = client
        .get_token_balance(creator, mint)
        .await
        .map_err(|e| format!("RPC-Abruf des Creator-Bestands fehlgeschlagen: {e}"))?;
    // A creator ATA can hold tokens bought outside the curve as well, but it
    // can never legitimately exceed the mint supply. Treat such data as
    // unconfirmed rather than reporting a bogus percentage.
    if raw_balance > raw_supply {
        return Ok(None);
    }
    Ok(Some(raw_balance as f64 / raw_supply as f64 * 100.0))
}

// ---------------------------------------------------------------------------
// Dexploit (optional, API key required)
// ---------------------------------------------------------------------------

/// Near-graduation / just-graduated row from Dexploit's discovery endpoints.
#[derive(Debug, Clone, Default)]
pub struct DexploitDiscovery {
    pub mint: String,
    pub name: Option<String>,
    pub symbol: Option<String>,
    pub image_url: Option<String>,
    pub creator: Option<String>,
    pub socials: Vec<SocialLinkView>,
    pub social_count: u32,
    pub created_at: Option<i64>,
    pub graduated_at: Option<i64>,
    /// REST returns 0..100. WebSocket events are normalised to the same scale
    /// by the service layer.
    pub bonding_pct: Option<f64>,
}

// `DexploitDiscovery` is constructed by the manager's discovery ingestion; the
// fields are populated directly by `parse_dexploit_rows` below.
impl DexploitDiscovery {
    pub fn from_row(row: &Value, graduated: bool) -> Option<Self> {
        let mint = row.get("mint").and_then(Value::as_str)?.trim().to_owned();
        if mint.is_empty() {
            return None;
        }
        let mut socials = Vec::new();
        if let Some(url) = nonempty_string(row.get("twitter")) {
            socials.push(SocialLinkView {
                kind: "twitter".into(),
                url,
            });
        }
        if let Some(url) = nonempty_string(row.get("telegram")) {
            socials.push(SocialLinkView {
                kind: "telegram".into(),
                url,
            });
        }
        if let Some(url) = nonempty_string(row.get("website")) {
            socials.push(SocialLinkView {
                kind: "website".into(),
                url,
            });
        }
        let social_count = count_socials(&socials);
        Some(Self {
            mint,
            name: nonempty_string(row.get("name")),
            symbol: nonempty_string(row.get("symbol")),
            image_url: nonempty_string(row.get("image_url")),
            creator: nonempty_string(row.get("creator")),
            socials,
            social_count,
            // `launch_at` is the on-chain launch time; `created_at` is the
            // registry insertion time and only a fallback for age checks.
            created_at: row
                .get("launch_at")
                .and_then(to_i64_secs)
                .or_else(|| row.get("created_at").and_then(to_i64_secs)),
            graduated_at: if graduated {
                row.get("graduated_at").and_then(to_i64_secs)
            } else {
                None
            },
            bonding_pct: row.get("bonding_pct").and_then(to_f64),
        })
    }
}

fn dexploit_error(body: &Value, status: u16) -> String {
    let message = body
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or("keine Fehlermeldung");
    let code = body
        .pointer("/error/code")
        .and_then(Value::as_str)
        .unwrap_or("HTTP_ERROR");
    format!("Dexploit-Fehler {code}: {message} (HTTP {status})")
}

async fn dexploit_get(
    client: &reqwest::Client,
    api_key: &str,
    path_and_query: &str,
) -> Result<Value, String> {
    let url = format!("https://api.dexploit.dev{path_and_query}");
    let response = client
        .get(&url)
        .header("X-API-Key", api_key)
        .send()
        .await
        .map_err(|error| format!("Dexploit-Anfrage fehlgeschlagen: {error}"))?;
    let status = response.status();
    let body: Value = response
        .json()
        .await
        .unwrap_or_else(|_| Value::Object(Default::default()));
    if !status.is_success() {
        return Err(dexploit_error(&body, status.as_u16()));
    }
    if body.get("success").and_then(Value::as_bool) == Some(false) {
        return Err(dexploit_error(&body, status.as_u16()));
    }
    Ok(body)
}

/// Fetch the near-graduation (status = `graduating`) or just-graduated list.
pub async fn fetch_dexploit_list(
    client: &reqwest::Client,
    api_key: &str,
    graduated: bool,
) -> Result<Vec<DexploitDiscovery>, String> {
    let endpoint = if graduated {
        "/tokens/multi/graduated?limit=100&venue=pumpfun"
    } else {
        "/tokens/multi/graduating?limit=100&venue=pumpfun"
    };
    let body = dexploit_get(client, api_key, endpoint).await?;
    let rows = body
        .get("results")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for row in &rows {
        if let Some(entry) = DexploitDiscovery::from_row(row, graduated) {
            out.push(entry);
        }
    }
    Ok(out)
}

/// Exact actor metrics from Dexploit's `intel` endpoint. Every field is
/// independently optional because Dexploit reports partial tag coverage.
#[derive(Debug, Clone, Default)]
pub struct DexploitIntel {
    pub unique_holders: Option<u32>,
    pub creator_held_pct: Option<f64>,
    pub top10_pct: Option<f64>,
    pub liquidity_usd: Option<f64>,
    pub sniper_pct: Option<f64>,
    pub insider_pct: Option<f64>,
    pub bundler_pct: Option<f64>,
}

pub async fn fetch_dexploit_intel(
    client: &reqwest::Client,
    api_key: &str,
    mint: &str,
) -> Result<Option<DexploitIntel>, String> {
    let body = dexploit_get(client, api_key, &format!("/tokens/{mint}/intel")).await?;
    let holder_complete = body
        .get("holder_data_status")
        .and_then(Value::as_str)
        == Some("ok");
    let mut out = DexploitIntel {
        unique_holders: if holder_complete {
            body.get("holders_count").and_then(to_u64).map(|v| v as u32)
        } else {
            None
        },
        creator_held_pct: if holder_complete {
            body.get("creator_held_pct").and_then(to_f64)
        } else {
            None
        },
        top10_pct: if body
            .pointer("/top10_pct/status")
            .and_then(Value::as_str)
            == Some("ready")
        {
            body.pointer("/top10_pct/value").and_then(to_f64)
        } else {
            None
        },
        liquidity_usd: body.get("liquidity_usd").and_then(to_f64),
        ..DexploitIntel::default()
    };
    if let Some(actors) = body.get("actors").and_then(Value::as_object) {
        let ok = |tag: &str| {
            actors
                .get(tag)
                .and_then(|actor| actor.get("tag_status"))
                .and_then(Value::as_str)
                == Some("ok")
        };
        if ok("sniper") {
            out.sniper_pct = actors
                .get("sniper")
                .and_then(|actor| actor.get("pct_of_circulating"))
                .and_then(to_f64)
                .map(|value| (value * 100.0).min(100.0));
        }
        if ok("insider") {
            out.insider_pct = actors
                .get("insider")
                .and_then(|actor| actor.get("pct_of_circulating"))
                .and_then(to_f64)
                .map(|value| (value * 100.0).min(100.0));
        }
        if ok("bundler") {
            out.bundler_pct = actors
                .get("bundler")
                .and_then(|actor| {
                    actor
                        .get("pct_held")
                        .or_else(|| actor.get("pct_of_circulating"))
                })
                .and_then(to_f64)
                .map(|value| (value * 100.0).min(100.0));
        }
    }
    Ok(Some(out))
}

// ---------------------------------------------------------------------------
// Solana RPC: bonding curves, launch metadata, local sniper/bundle heuristic
// ---------------------------------------------------------------------------

/// One on-chain curve observation. Progress is computed from the true reserve
/// (`real_sol_reserves`), not the virtual/API reserve inflated by mayhem mode.
#[derive(Debug, Clone)]
pub struct CurveReading {
    pub progress_pct: f64,
    pub complete: bool,
}

pub fn curve_address(mint: &str) -> Option<String> {
    let mint = Pubkey::from_str(mint).ok()?;
    Some(bonding_curve_address(&mint).to_string())
}

/// Refresh bonding curves for many mints in one (chunked) RPC call.
pub async fn refresh_curves(
    mints: &[String],
    graduation_sol: f64,
) -> Result<HashMap<String, CurveReading>, String> {
    if mints.is_empty() {
        return Ok(HashMap::new());
    }
    let client = own_rpc_client(Capability::WatchOtherWallets).map_err(|e| e.to_string())?;
    let mut keys = Vec::with_capacity(mints.len());
    for mint in mints {
        let pubkey = Pubkey::from_str(mint).map_err(|e| format!("Ungültige Mint {mint}: {e}"))?;
        keys.push(bonding_curve_address(&pubkey));
    }
    let accounts = client
        .get_multiple_accounts(&keys)
        .await
        .map_err(|e| format!("RPC-Aufruf getMultipleAccounts fehlgeschlagen: {e}"))?;
    let mut out = HashMap::with_capacity(mints.len());
    let threshold = graduation_sol.max(1.0) * 1_000_000_000.0;
    for ((mint, key), account) in mints.iter().zip(keys.iter()).zip(accounts.iter()) {
        let Some(account) = account.as_ref() else { continue };
        let Some(curve) = BondingCurve::decode(*key, &account.data) else {
            continue;
        };
        let progress = if curve.complete {
            100.0
        } else {
            ((curve.real_sol_reserves as f64 / threshold) * 100.0).clamp(0.0, 100.0)
        };
        out.insert(
            mint.clone(),
            CurveReading {
                progress_pct: progress,
                complete: curve.complete,
            },
        );
    }
    Ok(out)
}

/// Oldest signature for an address, paged backwards. Returns the oldest found
/// signature and whether the full history was traversed within `max_pages`.
async fn oldest_signature<C: RpcClientMethods>(
    client: &C,
    address: &Pubkey,
    max_pages: usize,
) -> Result<Option<(SignatureInfo, bool)>, String> {
    let mut before: Option<Signature> = None;
    let mut oldest: Option<SignatureInfo> = None;
    let mut exhausted = false;
    for _ in 0..max_pages {
        let page = client
            .get_signatures_for_address(address, Some(1000), before.as_ref(), None)
            .await
            .map_err(|e| format!("RPC-Aufruf getSignaturesForAddress fehlgeschlagen: {e}"))?;
        if page.is_empty() {
            exhausted = true;
            break;
        }
        let len = page.len();
        let Some(last) = page.last().cloned() else { break };
        before = Some(last.signature);
        oldest = Some(last);
        if len < 1000 {
            exhausted = true;
            break;
        }
    }
    Ok(oldest.map(|sig| (sig, exhausted)))
}

/// Earliest known on-chain block time for the mint account. This is only a
/// fallback when DexScreener/Dexploit did not provide a launch timestamp.
pub async fn fetch_creation_time(mint: &str) -> Result<Option<i64>, String> {
    let client = own_rpc_client(Capability::WatchOtherWallets).map_err(|e| e.to_string())?;
    let pubkey = Pubkey::from_str(mint).map_err(|e| format!("Ungültige Mint {mint}: {e}"))?;
    let Some((oldest, _)) = oldest_signature(client, &pubkey, 3).await? else {
        return Ok(None);
    };
    Ok(oldest.block_time)
}

/// Result of the local top-holder acquisition heuristic.
#[derive(Debug, Clone, Default)]
pub struct HeuristicReading {
    pub bundled_pct: Option<f64>,
    pub sniper_pct: Option<f64>,
    pub holders_examined: usize,
    pub coverage_note: Option<String>,
}

/// Local approximation of the Dexploit actor metrics.
///
/// For the top N non-vault holders (Rugcheck gives the token accounts) we look
/// up the *oldest* transaction of each token account:
///   * acquired in the mint's creation transaction -> bundled;
///   * acquired within the first 30 slots after launch -> sniper.
///
/// It is deliberately conservative: if the RPC does not return the complete
/// account history for a holder, that holder is skipped and the coverage note
/// says so. The UI labels results as `local heuristic`.
pub async fn compute_local_heuristic(
    mint: &str,
    holders: &[TopHolderAccount],
    limit: usize,
) -> Result<HeuristicReading, String> {
    let client = own_rpc_client(Capability::WatchOtherWallets).map_err(|e| e.to_string())?;
    let mint_key = Pubkey::from_str(mint).map_err(|e| format!("Ungültige Mint {mint}: {e}"))?;
    let Some((creation, creation_exhausted)) = oldest_signature(client, &mint_key, 3).await? else {
        return Err("Die Mint-Erstellungstransaktion ist über RPC nicht verfügbar".into());
    };
    if !creation_exhausted {
        return Err("Die Mint-Historie ist zu lang, um den Erstellungs-Slot zu bestimmen".into());
    }
    let creation_signature = creation.signature.to_string();
    let creation_slot = creation.slot;

    let candidates: Vec<&TopHolderAccount> = holders
        .iter()
        .filter(|holder| !holder.insider)
        .take(limit)
        .collect();
    if candidates.is_empty() {
        return Ok(HeuristicReading {
            bundled_pct: Some(0.0),
            sniper_pct: Some(0.0),
            holders_examined: 0,
            coverage_note: None,
        });
    }

    let mut bundled = 0.0;
    let mut sniper = 0.0;
    let mut examined = 0usize;
    let mut skipped = 0usize;
    for holder in &candidates {
        let Ok(account) = Pubkey::from_str(&holder.token_account) else {
            skipped += 1;
            continue;
        };
        let oldest = match oldest_signature(client, &account, 3).await {
            Ok(value) => value,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        let Some((first, exhausted)) = oldest else {
            skipped += 1;
            continue;
        };
        if !exhausted {
            // We found 3000 signatures without reaching the beginning; the
            // acquisition transaction is unknown for this holder.
            skipped += 1;
            continue;
        }
        examined += 1;
        if first.signature.to_string() == creation_signature {
            bundled += holder.pct;
        } else if first.slot >= creation_slot && first.slot <= creation_slot.saturating_add(30) {
            sniper += holder.pct;
        }
    }
    if examined == 0 {
        return Err("Über RPC konnte keine Halter-Erwerbshistorie geprüft werden".into());
    }
    let mut note = format!(
        "Lokale Heuristik: Ersterwerb von {} Top-Halter(n) geprüft{}",
        examined,
        if skipped > 0 {
            format!("; {skipped} Halter wegen unvollständiger RPC-Historie übersprungen")
        } else {
            String::new()
        }
    );
    if limited(limit, holders) {
        note.push_str("; nur die Top-Halter sind erfasst, nicht alle Wallets");
    }
    Ok(HeuristicReading {
        bundled_pct: Some(bundled.min(100.0)),
        sniper_pct: Some(sniper.min(100.0)),
        holders_examined: examined,
        coverage_note: Some(note),
    })
}

fn limited(limit: usize, holders: &[TopHolderAccount]) -> bool {
    holders.iter().filter(|holder| !holder.insider).count() > limit
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(kind: &str, url: &str) -> SocialLinkView {
        SocialLinkView {
            kind: kind.into(),
            url: url.into(),
        }
    }

    #[test]
    fn social_count_counts_x_links_only() {
        let links = vec![
            link("twitter", "https://x.com/screenerbot"),
            link("x", "https://x.com/screenerbot/status/1"),
            link("website", "https://twitter.com/screenerbot"),
            link("telegram", "https://t.me/screenerbot"),
            link("discord", "https://discord.gg/screenerbot"),
            link("website", "https://screenerbot.io"),
        ];
        // Twitter/X kinds and mirrored x.com/twitter.com URLs count; Telegram,
        // Discord and websites are deliberately ignored by the filter.
        assert_eq!(count_socials(&links), 3);
    }

    #[test]
    fn lookalike_or_foreign_hosts_do_not_count_as_x() {
        let links = vec![
            link("website", "https://notx.com/screenerbot"),
            link("website", "https://x.com.evil.example/screenerbot"),
            link("website", "https://example.com/x.com"),
        ];
        assert_eq!(count_socials(&links), 0);
    }

    #[test]
    fn lp_burn_share_requires_consistent_supply() {
        // Normal PumpSwap migration pool: the LP mint supply is far below the
        // pool's LP-supply snapshot because the migration burns the liquidity.
        let burn = lp_burned_pct(200, 50).expect("consistent supply");
        assert!((burn - 75.0).abs() < 1e-9);

        // A fully burned migration pool.
        assert_eq!(lp_burned_pct(100, 0), Some(100.0));

        // A mint supply above the pool snapshot cannot be a migration burn and
        // must remain unconfirmed instead of producing a negative percentage.
        assert_eq!(lp_burned_pct(100, 101), None);
        assert_eq!(lp_burned_pct(0, 0), None);
    }

    #[test]
    fn effective_liquidity_adds_signed_virtual_reserve() {
        // 1 SOL in the quote vault, plus a zero virtual reserve.
        let liquidity = effective_liquidity_sol(1.0, 0).expect("positive liquidity");
        assert!((liquidity - 1.0).abs() < 1e-9);

        // The virtual reserve can be negative; it is added in lamports, not UI
        // units. A result at or below zero is not a usable measurement.
        let liquidity = effective_liquidity_sol(2.0, -500_000_000).expect("positive after virtual");
        assert!((liquidity - 1.5).abs() < 1e-9);
        // Exactly zero and negative results are not a confirmed positive pool.
        assert_eq!(effective_liquidity_sol(0.5, -500_000_000), None);
        assert_eq!(effective_liquidity_sol(0.25, -500_000_000), None);
        assert_eq!(effective_liquidity_sol(f64::NAN, 0), None);
    }
}
