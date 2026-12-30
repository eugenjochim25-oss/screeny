// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Data model shared by the migration filter engine, the data sources and the
//! dashboard API. Keeping the engine's inputs/outputs as plain serializable data
//! makes every filter decision inspectable in the UI ("why did this token fail?").

use serde::{Deserialize, Serialize};

/// Lifecycle of a token inside the migration screener.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MigrationStatus {
    /// On the Pump.fun bonding curve with progress >= the configured minimum.
    AlmostGraduating,
    /// A migration signal was observed but the PumpSwap pool has not been
    /// confirmed yet (PumpPortal migration frame, curve.complete, Dexploit
    /// graduating event at 100%).
    Migrating,
    /// Migration confirmed (PumpSwap pair or Dexploit graduated event) and the
    /// token is inside the "just migrated" observation window.
    JustMigrated,
}

impl MigrationStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::AlmostGraduating => "Fast graduiert",
            Self::Migrating => "Migrierend",
            Self::JustMigrated => "Gerade migriert",
        }
    }
}

/// Whether a check belongs to the mandatory or the quality gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckGroup {
    Mandatory,
    Quality,
}

/// Result of one filter check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Pass,
    Fail,
    Pending,
}

/// One evaluated filter check. `value`/`limit` are numeric where meaningful;
/// `value_text`/`limit_text` are the exact strings rendered by the dashboard.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilterCheck {
    pub id: String,
    pub label: String,
    pub group: CheckGroup,
    pub status: CheckStatus,
    pub value: Option<f64>,
    pub limit: Option<f64>,
    pub value_text: String,
    pub limit_text: String,
    pub detail: Option<String>,
}

/// Complete filter result for one token.
///
/// Three outcomes are kept distinct so the dashboard does not present an
/// incomplete evaluation as a passed one:
/// * `passed` – every check is `Pass`.
/// * `awaiting` – no check failed, but at least one is still `Pending`
///   (missing measurement or a post-migration check not applicable yet).
/// * rejected (neither flag) – at least one concrete `Fail`.
///
/// Pending checks are data gaps and never count as filter errors, but they do
/// keep a token in the "Prüfung ausstehend" bucket until they are resolved.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FilterEvaluation {
    pub passed: bool,
    pub awaiting: bool,
    pub checks: Vec<FilterCheck>,
}

impl FilterEvaluation {
    pub fn failed_ids(&self) -> Vec<String> {
        self.checks
            .iter()
            .filter(|c| c.status == CheckStatus::Fail)
            .map(|c| c.id.clone())
            .collect()
    }

    pub fn failed_count(&self) -> usize {
        self.checks
            .iter()
            .filter(|c| c.status == CheckStatus::Fail)
            .count()
    }

    pub fn pending_count(&self) -> usize {
        self.checks
            .iter()
            .filter(|c| c.status == CheckStatus::Pending)
            .count()
    }
}

/// Social/website link discovered from DexScreener or metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SocialLinkView {
    pub kind: String,
    pub url: String,
}

/// All enrichment data for one token. Every metric is optional: a missing value
/// is visible as unknown in the check details, never silently coerced to zero.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenMetrics {
    /// Token creation time (Unix seconds), usually the Pump.fun pair creation.
    pub created_at: Option<i64>,
    /// Curve progress 0..100. `None` once the curve has been migrated and its
    /// reserves were zeroed by Pump.fun.
    pub curve_progress_pct: Option<f64>,
    pub curve_complete: Option<bool>,
    pub dev_holding_pct: Option<f64>,
    pub top1_holder_pct: Option<f64>,
    pub top10_holders_pct: Option<f64>,
    pub bundled_insider_pct: Option<f64>,
    pub sniper_holding_pct: Option<f64>,
    pub unique_holders: Option<u32>,
    /// SOL-denominated PumpSwap pool liquidity after migration.
    pub liquidity_sol: Option<f64>,
    pub mint_authority_revoked: Option<bool>,
    pub freeze_authority_revoked: Option<bool>,
    pub lp_locked_pct: Option<f64>,
    /// Number of X (Twitter) links only. Telegram and other social links remain
    /// in `socials` for display but are not counted by the social filter.
    pub social_count: Option<u32>,
    pub socials: Vec<SocialLinkView>,
    pub price_usd: Option<f64>,
    pub liquidity_usd: Option<f64>,
    pub market_cap_usd: Option<f64>,
    pub name: Option<String>,
    pub symbol: Option<String>,
    pub image_url: Option<String>,
    pub creator: Option<String>,
    pub curve_address: Option<String>,
    pub pool_address: Option<String>,
    /// Where the holder concentration numbers came from, e.g. "rugcheck" or
    /// "dexploit". Displayed in the detail dialog so heuristic values are never
    /// mistaken for canonical exchange data.
    pub holders_source: Option<String>,
    pub dev_source: Option<String>,
    pub bundled_insider_source: Option<String>,
    pub sniper_source: Option<String>,
    pub curve_source: Option<String>,
    pub liquidity_source: Option<String>,
    /// Source of the confirmed LP burned/locked measurement, e.g. "pumpswap_rpc".
    pub lp_source: Option<String>,
    /// Human-readable coverage warnings (partial holder data, heuristic ranges).
    pub coverage_notes: Vec<String>,
}

/// A token's current dev-holding observation. The screener keeps a short
/// rolling window to detect a large sell before graduation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevSample {
    pub ts: i64,
    pub pct: f64,
}

/// Top-holder entry after curve/pool vault exclusion, used by the local sniper
/// heuristic. Kept internal (`serde(skip)`) so vault addresses are not exposed
/// in the dashboard payload.
#[derive(Debug, Clone)]
pub struct TopHolderAccount {
    /// Token account address (used for the first-acquisition signature lookup).
    pub token_account: String,
    pub owner: String,
    pub pct: f64,
    pub insider: bool,
}

/// Internal holder snapshot returned by the Rugcheck source.
#[derive(Debug, Clone, Default)]
pub struct HolderSnapshot {
    pub top_holders: Vec<TopHolderAccount>,
    pub excluded_vaults: u32,
    pub total_holders: Option<u32>,
    /// Sum of `insiderNetworks[].currentHolding / supply * 100`.
    pub insider_networks_pct: Option<f64>,
}

/// Result of the local on-chain sniper/bundler heuristic. Only top holders are
/// examined; this is explicitly labelled "local heuristic" in the UI.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LocalHeuristic {
    pub bundled_pct: Option<f64>,
    pub sniper_pct: Option<f64>,
    pub computed_at: i64,
    pub holders_examined: usize,
    pub coverage_note: Option<String>,
}

/// One tracked candidate.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenRecord {
    pub mint: String,
    /// Unix seconds when this screener first saw the token.
    pub first_seen_at: i64,
    pub last_updated_at: i64,
    pub last_enriched_at: Option<i64>,
    #[serde(skip)]
    pub last_enrich_attempt_at: Option<i64>,
    #[serde(skip)]
    pub last_onchain_at: Option<i64>,
    pub status: MigrationStatus,
    /// Approximate migration time (Unix seconds).
    pub migrated_at: Option<i64>,
    /// True once a PumpSwap pool (or trusted Dexploit graduation event)
    /// confirms the migration. While false a `Migrating` token is provisional.
    pub migration_confirmed: bool,
    /// Price at (or first seen after) migration, used for the tracked
    /// post-migration performance metric.
    pub entry_price_usd: Option<f64>,
    #[serde(skip)]
    pub entry_price_finalized: bool,
    /// Discovery origins, e.g. "pump_portal", "dexploit", "onchain".
    pub discovery_sources: Vec<String>,
    pub metrics: TokenMetrics,
    pub evaluation: FilterEvaluation,
    pub dev_history: Vec<DevSample>,
    /// Active temporary threshold override for this token, if any.
    pub override_active: bool,
    #[serde(skip)]
    pub holders: Option<HolderSnapshot>,
    #[serde(skip)]
    pub heuristic: Option<LocalHeuristic>,
    #[serde(skip)]
    pub last_heuristic_at: Option<i64>,
}

impl TokenRecord {
    pub fn display_symbol(&self) -> String {
        self.metrics
            .symbol
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let end = self.mint.len().min(6);
                format!("{}…", &self.mint[..end])
            })
    }
}

/// Price observations fixed to the 1h, 6h and 24h post-migration horizons.
/// Values are only filled once the horizon has actually elapsed; old history
/// rows deserialize with all fields unset.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HorizonPrices {
    #[serde(default)]
    pub price_1h_usd: Option<f64>,
    #[serde(default)]
    pub price_6h_usd: Option<f64>,
    #[serde(default)]
    pub price_24h_usd: Option<f64>,
}

/// Aggregated return at one fixed horizon. Only passed migrations with both an
/// entry price and a confirmed horizon observation are included.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HorizonPerformance {
    #[serde(default)]
    pub median_pct: Option<f64>,
    #[serde(default)]
    pub samples: usize,
}

/// Persistent row used for the 1h/6h/24h migration statistics and the fixed
/// horizon post-migration performance. One row per mint.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MigrationHistoryEntry {
    pub mint: String,
    pub symbol: Option<String>,
    pub name: Option<String>,
    pub migrated_at: i64,
    pub detected_at: i64,
    pub passed_filters: bool,
    /// True when the last evaluation had no failures but at least one pending
    /// check. Missing from older persisted history rows, hence the serde default.
    #[serde(default)]
    pub awaiting_filters: bool,
    pub origin: String,
    pub entry_price_usd: Option<f64>,
    pub last_price_usd: Option<f64>,
    pub last_updated_at: i64,
    /// Complete Pass/Fail/Pending check snapshot from the latest evaluation.
    /// Stored for rejected and awaiting migrations too, so the history modal can
    /// explain exactly why a token did not pass.
    #[serde(default)]
    pub checks: Vec<FilterCheck>,
    /// First confirmed price after 1h / 6h / 24h since migration.
    #[serde(default)]
    pub horizon_prices: HorizonPrices,
}

/// Connection health of a discovery feed, shown prominently in the dashboard.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceStatus {
    pub id: String,
    pub label: String,
    pub enabled: bool,
    pub connected: bool,
    pub detail: String,
    pub last_event_at: Option<i64>,
}

/// Active filter descriptor rendered in "Filter-Übersicht".
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveFilter {
    pub id: String,
    pub label: String,
    pub group: CheckGroup,
    pub limit: f64,
    pub unit: String,
    pub limit_text: String,
    pub description: String,
}

/// Pass/fail/pending counts per filter across all tracked candidates.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilterStat {
    pub id: String,
    pub label: String,
    pub pass: usize,
    pub fail: usize,
    pub pending: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StatusCounts {
    pub tracked: usize,
    /// Tokens where every check currently passes (no fail, no pending).
    pub passed: usize,
    /// Tokens with no failed check but at least one pending check.
    pub awaiting: usize,
    /// Tokens with at least one concrete failed check.
    pub rejected: usize,
    pub almost_graduating: usize,
    pub migrating: usize,
    pub just_migrated: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MigrationStats {
    pub migrations_1h: usize,
    pub migrations_6h: usize,
    pub migrations_24h: usize,
    pub observed_1h: usize,
    pub observed_6h: usize,
    pub observed_24h: usize,
    /// Passed-only fixed-horizon performance (median, sample count).
    #[serde(default)]
    pub performance_1h: HorizonPerformance,
    #[serde(default)]
    pub performance_6h: HorizonPerformance,
    #[serde(default)]
    pub performance_24h: HorizonPerformance,
}

/// Open bot position, trimmed for the dashboard stats block.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenPositionView {
    pub mint: String,
    pub symbol: Option<String>,
    pub name: Option<String>,
    pub entry_price: Option<f64>,
    pub current_price: Option<f64>,
    pub unrealized_pnl_percent: Option<f64>,
    pub entry_size_native: Option<f64>,
    /// Provenance and management policy make the remaining migration-related
    /// positions distinguishable from older/manual wallet positions.
    pub origin: String,
    pub management: String,
}

/// Discovery settings safe to expose to the browser (API key redacted).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublicDiscoverySettings {
    pub pump_portal_enabled: bool,
    pub dexploit_enabled: bool,
    pub local_heuristics_enabled: bool,
    pub pumpfun_graduation_sol: f64,
}

/// Dashboard payload. One poll gives the page everything it needs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Dashboard {
    pub generated_at: i64,
    pub counts: StatusCounts,
    pub active_filters: Vec<ActiveFilter>,
    pub filter_stats: Vec<FilterStat>,
    /// Tokens where every check currently passes.
    pub feed: Vec<TokenRecord>,
    /// Tokens without a failed check that still have at least one pending check.
    /// They are deliberately not part of `feed` / `counts.passed`.
    pub awaiting_feed: Vec<TokenRecord>,
    pub stats: MigrationStats,
    pub open_positions: Vec<OpenPositionView>,
    pub sources: Vec<SourceStatus>,
    pub coverage: Vec<String>,
    pub thresholds: crate::migration::settings::FilterThresholds,
    pub runtime: crate::migration::settings::RuntimeSettings,
    pub discovery: PublicDiscoverySettings,
    pub active_overrides: usize,
    pub history: Vec<MigrationHistoryEntry>,
}

/// Detail response for a single token (including rejected tokens).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenDetail {
    pub token: TokenRecord,
    pub effective_thresholds: crate::migration::settings::FilterThresholds,
    pub history: Option<MigrationHistoryEntry>,
}
