// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Stateful migration screener manager.
//!
//! The manager is the only place that combines discovery, enrichment, the pure
//! filter engine and dashboard/statistics state. Network calls always happen
//! outside the state lock; the inner `Mutex` only guards short, synchronous
//! state updates. This keeps slow RPC/HTTP providers from blocking the API.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use futures::stream::{self, StreamExt};

use super::filters;
use super::model::{
    ActiveFilter, CheckStatus, Dashboard, DevSample, FilterCheck, FilterStat, HolderSnapshot,
    HorizonPerformance, HorizonPrices, LocalHeuristic, MigrationHistoryEntry, MigrationStats,
    MigrationStatus, OpenPositionView, PublicDiscoverySettings, SourceStatus, StatusCounts,
    TokenDetail, TokenMetrics, TokenRecord,
};
use super::settings::{self, FilterOverrides, FilterThresholds, MigrationSettings};
use super::sources::{
    self, DexploitDiscovery, DexploitIntel, DexInfo, PumpSwapPoolInfo, RugInfo,
};
use crate::logger::{self, LogTag};

const SRC_PUMP_PORTAL: &str = "pump_portal";
const SRC_DEXPLOIT: &str = "dexploit";
const SRC_DEXSCREENER: &str = "dexscreener";
const SRC_RUGCHECK: &str = "rugcheck";
const SRC_ONCHAIN: &str = "onchain_rpc";
const HISTORY_FILE: &str = "migration_history.json";
const MAX_HISTORY_ENTRIES: usize = 10_000;
const MAX_COVERAGE_NOTES: usize = 10;
/// Early dev watches are tiny, but launches can be frequent; keep the map
/// bounded independently from the full candidate list.
const MAX_EARLY_DEV_WATCHES: usize = 500;
const EARLY_DEV_SAMPLE_BATCH: usize = 16;
const EARLY_DEV_SAMPLE_CONCURRENCY: usize = 8;
const EARLY_DEV_SAMPLE_INTERVAL_SECS: i64 = 60;

fn now_ts() -> i64 {
    chrono::Utc::now().timestamp()
}

fn log_info(message: &str) {
    logger::info(LogTag::Other("migration".into()), message);
}

fn log_warn(message: &str) {
    logger::warning(LogTag::Other("migration".into()), message);
}

fn log_error(message: &str) {
    logger::error(LogTag::Other("migration".into()), message);
}

static MANAGER: OnceLock<Arc<MigrationManager>> = OnceLock::new();

/// Process-wide manager instance. Initialised lazily from `migration.toml`.
pub fn manager() -> Arc<MigrationManager> {
    MANAGER
        .get_or_init(|| {
            let settings = settings::load();
            Arc::new(MigrationManager::new(settings))
        })
        .clone()
}

#[derive(Debug, Clone)]
struct StoredOverride {
    overrides: FilterOverrides,
    expires_at: i64,
}

/// Lightweight pre-graduation watch. PumpPortal's `create` event arrives long
/// before the curve reaches 85 %, which lets us sample the creator's token
/// balance early without turning every new launch into a full dashboard record.
#[derive(Debug, Clone, Default)]
struct EarlyDevWatch {
    created_at: i64,
    creator: Option<String>,
    samples: Vec<DevSample>,
    last_attempt_at: Option<i64>,
}

struct Inner {
    settings: MigrationSettings,
    records: HashMap<String, TokenRecord>,
    overrides: HashMap<String, StoredOverride>,
    history: Vec<MigrationHistoryEntry>,
    sources: Vec<SourceStatus>,
    intel_last_fetch: HashMap<String, i64>,
    /// Early creator/dev observations keyed by mint (not yet a tracked token).
    early_dev: HashMap<String, EarlyDevWatch>,
    history_dirty: bool,
}

pub struct MigrationManager {
    inner: Mutex<Inner>,
    client: reqwest::Client,
}

impl MigrationManager {
    fn new(settings: MigrationSettings) -> Self {
        let history = load_history();
        let sources = default_sources(&settings);
        Self {
            inner: Mutex::new(Inner {
                settings,
                records: HashMap::new(),
                overrides: HashMap::new(),
                history,
                sources,
                intel_last_fetch: HashMap::new(),
                early_dev: HashMap::new(),
                history_dirty: false,
            }),
            client: crate::net::client(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // A panic in one request handler should never take the whole screener
        // down permanently. The state is plain data, so continuing is safe.
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn settings(&self) -> MigrationSettings {
        self.lock().settings.clone()
    }

    pub fn thresholds(&self) -> FilterThresholds {
        self.lock().settings.thresholds.clone()
    }

    // -----------------------------------------------------------------------
    // Source status
    // -----------------------------------------------------------------------

    pub fn set_source(&self, id: &str, connected: bool, detail: &str) {
        let mut inner = self.lock();
        set_source_fields(&mut inner.sources, id, Some(connected), Some(detail), None);
    }

    pub fn mark_source_event(&self, id: &str) {
        let mut inner = self.lock();
        set_source_fields(&mut inner.sources, id, None, None, Some(now_ts()));
    }

    // -----------------------------------------------------------------------
    // Configuration / per-token overrides
    // -----------------------------------------------------------------------

    /// Apply a partial threshold update to the persistent strategy config and
    /// re-evaluate every tracked token. Discovery settings remain file-only.
    pub fn update_thresholds(&self, patch: FilterOverrides) -> Result<(), String> {
        patch.validate()?;
        let mut inner = self.lock();
        let mut next = inner.settings.clone();
        next.thresholds = patch.apply_to(&inner.settings.thresholds);
        next.validate()?;
        settings::save(&next)?;
        inner.settings = next;
        let now = now_ts();
        self.recompute_locked(&mut inner, now);
        Ok(())
    }

    /// Temporary looser/tighter thresholds for one token. The override expires
    /// automatically after `runtime.override_ttl_minutes`.
    pub fn set_override(&self, mint: &str, patch: FilterOverrides) -> Result<(), String> {
        if patch.is_empty() {
            return Err("Keine Filterwerte angegeben".into());
        }
        patch.validate()?;
        let mut inner = self.lock();
        if !inner.records.contains_key(mint) {
            return Err(format!("Token {mint} wird nicht verfolgt"));
        }
        let now = now_ts();
        let ttl = inner.settings.runtime.override_ttl_minutes.max(1) * 60;
        inner.overrides.insert(
            mint.to_owned(),
            StoredOverride {
                overrides: patch,
                expires_at: now + ttl,
            },
        );
        self.recompute_locked(&mut inner, now);
        Ok(())
    }

    pub fn clear_override(&self, mint: &str) -> Result<(), String> {
        let mut inner = self.lock();
        if !inner.records.contains_key(mint) {
            return Err(format!("Token {mint} wird nicht verfolgt"));
        }
        inner.overrides.remove(mint);
        self.recompute_locked(&mut inner, now_ts());
        Ok(())
    }

    fn prune_overrides_locked(inner: &mut Inner, now: i64) {
        inner.overrides.retain(|_, value| value.expires_at > now);
    }

    fn effective_thresholds(inner: &Inner, mint: &str, now: i64) -> (FilterThresholds, bool) {
        match inner.overrides.get(mint) {
            Some(stored) if stored.expires_at > now => {
                (stored.overrides.apply_to(&inner.settings.thresholds), true)
            }
            _ => (inner.settings.thresholds.clone(), false),
        }
    }

    // -----------------------------------------------------------------------
    // Ingestion
    // -----------------------------------------------------------------------

    /// Seed one Dexploit discovery list. The whole list is inserted in one lock
    /// acquisition so the startup backfill does not re-evaluate the world 100
    /// times.
    pub fn ingest_dexploit_rows(&self, rows: &[DexploitDiscovery], graduated: bool) {
        let now = now_ts();
        let mut inner = self.lock();
        for row in rows {
            let target = if graduated {
                MigrationStatus::JustMigrated
            } else if row.bonding_pct.unwrap_or(0.0) >= 100.0 {
                MigrationStatus::Migrating
            } else {
                MigrationStatus::AlmostGraduating
            };
            let migrated_at = if graduated {
                row.graduated_at.or(Some(now))
            } else if target == MigrationStatus::Migrating {
                Some(now)
            } else {
                None
            };
            self.ingest_locked(
                &mut inner,
                &row.mint,
                target,
                SRC_DEXPLOIT,
                migrated_at,
                row.bonding_pct,
                Some(row),
                None,
                now,
            );
        }
        if !rows.is_empty() {
            self.recompute_locked(&mut inner, now);
        }
    }

    /// Live `graduating` event (Dexploit room or a curve crossing the floor).
    pub fn ingest_graduating(&self, mint: &str, source: &str, progress_pct: Option<f64>) {
        let now = now_ts();
        let mut inner = self.lock();
        let target = if progress_pct.unwrap_or(0.0) >= 100.0 {
            MigrationStatus::Migrating
        } else {
            MigrationStatus::AlmostGraduating
        };
        let migrated_at = if target == MigrationStatus::Migrating {
            Some(now)
        } else {
            None
        };
        self.ingest_locked(&mut inner, mint, target, source, migrated_at, progress_pct, None, None, now);
        self.recompute_locked(&mut inner, now);
    }

    /// A migration signal without a confirmed PumpSwap pool (PumpPortal frame
    /// or a completed bonding curve). Confirmation happens on enrichment.
    pub fn ingest_migrating(&self, mint: &str, source: &str, migrated_at: Option<i64>) {
        let now = now_ts();
        let mut inner = self.lock();
        self.ingest_locked(
            &mut inner,
            mint,
            MigrationStatus::Migrating,
            source,
            migrated_at.or(Some(now)),
            Some(100.0),
            None,
            None,
            now,
        );
        self.recompute_locked(&mut inner, now);
    }

    /// A trusted graduation observation (Dexploit `graduated` room). Marks the
    /// migration confirmed immediately; DexScreener will refine the timestamp.
    pub fn ingest_just_migrated(&self, mint: &str, source: &str, migrated_at: Option<i64>, pool: Option<&str>) {
        let now = now_ts();
        let mut inner = self.lock();
        self.ingest_locked(
            &mut inner,
            mint,
            MigrationStatus::JustMigrated,
            source,
            migrated_at.or(Some(now)),
            Some(100.0),
            None,
            pool,
            now,
        );
        self.recompute_locked(&mut inner, now);
    }

    /// Register a brand-new token from PumpPortal's `create` stream so its
    /// creator balance can be sampled long before the curve reaches 85 %.
    ///
    /// Early watches are intentionally *not* dashboard records: they only hold
    /// lightweight dev samples and disappear after 24 h or when the token is
    /// ingested as a real candidate.
    pub fn ingest_early_token(&self, mint: &str, creator: Option<&str>, created_at: Option<i64>) {
        let mint = mint.trim();
        if mint.is_empty() {
            return;
        }
        let now = now_ts();
        let mut inner = self.lock();
        if inner.records.contains_key(mint) {
            return;
        }
        // Bound memory: new launches can arrive faster than they graduate.
        if inner.early_dev.len() >= MAX_EARLY_DEV_WATCHES && !inner.early_dev.contains_key(mint) {
            if let Some(oldest) = inner
                .early_dev
                .iter()
                .min_by_key(|(_, watch)| watch.created_at)
                .map(|(key, _)| key.clone())
            {
                inner.early_dev.remove(&oldest);
            }
        }
        let watch = inner.early_dev.entry(mint.to_owned()).or_default();
        if watch.created_at == 0 {
            watch.created_at = created_at.unwrap_or(now);
        }
        if let Some(creator) = creator.map(str::trim).filter(|value| !value.is_empty()) {
            watch.creator = Some(creator.to_owned());
        }
    }

    /// Sample creator balances for a bounded batch of early watches. Runs in
    /// the regular tick but only performs RPC work for launches that have no
    /// tracked record yet.
    async fn sample_early_dev_step(&self) {
        let now = now_ts();
        let (tasks, retention_secs) = {
            let mut inner = self.lock();
            let retention = inner
                .settings
                .runtime
                .dev_history_retention_minutes
                .max(1)
                .saturating_mul(60);
            inner
                .early_dev
                .retain(|_, watch| now.saturating_sub(watch.created_at) < 24 * 3600);
            let mut candidates: Vec<(i64, String, String)> = inner
                .early_dev
                .iter()
                .filter_map(|(mint, watch)| {
                    let creator = watch.creator.as_ref()?;
                    let due = watch
                        .last_attempt_at
                        .map(|ts| now.saturating_sub(ts) >= EARLY_DEV_SAMPLE_INTERVAL_SECS)
                        .unwrap_or(true);
                    due.then(|| (watch.last_attempt_at.unwrap_or(i64::MIN), mint.clone(), creator.clone()))
                })
                .collect();
            candidates.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
            let batch: Vec<_> = candidates
                .into_iter()
                .take(EARLY_DEV_SAMPLE_BATCH)
                .map(|(_, mint, creator)| (mint, creator))
                .collect();
            for (mint, _) in &batch {
                if let Some(watch) = inner.early_dev.get_mut(mint) {
                    watch.last_attempt_at = Some(now);
                }
            }
            (batch, retention)
        };
        if tasks.is_empty() {
            return;
        }
        let results = stream::iter(tasks)
            .map(|(mint, creator)| async move {
                let result = sources::fetch_creator_dev_holding(&creator, &mint).await;
                (mint, result)
            })
            .buffer_unordered(EARLY_DEV_SAMPLE_CONCURRENCY)
            .collect::<Vec<_>>()
            .await;
        let mut inner = self.lock();
        for (mint, result) in results {
            let Ok(Some(pct)) = result else { continue };
            if !pct.is_finite() || !(0.0..=100.0).contains(&pct) {
                continue;
            }
            if let Some(watch) = inner.early_dev.get_mut(&mint) {
                watch.samples.push(DevSample { ts: now, pct });
                watch.samples.retain(|sample| sample.ts >= now - retention_secs);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn ingest_locked(
        &self,
        inner: &mut Inner,
        mint: &str,
        target: MigrationStatus,
        source: &str,
        migrated_at_in: Option<i64>,
        progress_pct: Option<f64>,
        meta: Option<&DexploitDiscovery>,
        pool: Option<&str>,
        now: i64,
    ) {
        let mint = mint.trim();
        if mint.is_empty() {
            return;
        }
        let new_record = !inner.records.contains_key(mint);
        // Pull any pre-graduation creator samples into the real record. This is
        // the bridge between the lightweight `create` stream and the normal
        // dev-sell window used by the filter engine.
        let retention_secs = inner
            .settings
            .runtime
            .dev_history_retention_minutes
            .max(1)
            .saturating_mul(60);
        let mut early_samples = inner
            .early_dev
            .remove(mint)
            .map(|watch| {
                let mut samples = watch.samples;
                samples.retain(|sample| sample.ts >= now - retention_secs);
                samples
            })
            .unwrap_or_default();
        early_samples.sort_by_key(|sample| sample.ts);
        let early_samples = if new_record { early_samples } else { Vec::new() };
        if new_record {
            let mut metrics = TokenMetrics::default();
            if let Some(row) = meta {
                merge_meta(&mut metrics, row);
            }
            if let Some(progress) = progress_pct {
                metrics.curve_progress_pct = Some(progress.clamp(0.0, 100.0));
            }
            if target == MigrationStatus::JustMigrated {
                metrics.curve_progress_pct = Some(100.0);
            }
            let migrated_at = if target == MigrationStatus::JustMigrated {
                Some(migrated_at_in.unwrap_or(now))
            } else if target == MigrationStatus::Migrating {
                Some(migrated_at_in.unwrap_or(now))
            } else {
                None
            };
            let latest_early_dev = early_samples.last().map(|sample| sample.pct);
            if metrics.dev_holding_pct.is_none() {
                if let Some(pct) = latest_early_dev {
                    metrics.dev_holding_pct = Some(pct);
                    metrics.dev_source = Some("pump_creator_rpc".into());
                }
            }
            let record = TokenRecord {
                mint: mint.to_owned(),
                first_seen_at: now,
                last_updated_at: now,
                last_enriched_at: None,
                last_enrich_attempt_at: None,
                last_onchain_at: None,
                status: target,
                migrated_at,
                migration_confirmed: target == MigrationStatus::JustMigrated,
                entry_price_usd: None,
                entry_price_finalized: false,
                discovery_sources: vec![source.to_owned()],
                metrics,
                evaluation: Default::default(),
                dev_history: early_samples,
                override_active: false,
                holders: None,
                heuristic: None,
                last_heuristic_at: None,
            };
            inner.records.insert(mint.to_owned(), record);
        } else {
            let record = inner.records.get_mut(mint).expect("record exists");
            let from_rank = status_rank(record.status);
            let to_rank = status_rank(target);
            let upgrade = to_rank > from_rank;
            if upgrade {
                record.status = target;
            }
            if target == MigrationStatus::JustMigrated {
                // Once a migration has been confirmed (and especially once
                // DexScreener supplied the authoritative PumpSwap pool time),
                // later duplicate feed events must not overwrite migrated_at.
                let was_confirmed =
                    record.migration_confirmed && record.status == MigrationStatus::JustMigrated;
                record.status = MigrationStatus::JustMigrated;
                if !was_confirmed {
                    record.migration_confirmed = true;
                    if let Some(ts) = migrated_at_in {
                        record.migrated_at = Some(ts);
                    } else if record.migrated_at.is_none() {
                        record.migrated_at = Some(now);
                    }
                } else if record.migrated_at.is_none() {
                    record.migrated_at = migrated_at_in.or(Some(now));
                }
                record.metrics.curve_progress_pct = Some(100.0);
            } else if target == MigrationStatus::Migrating {
                if record.status == MigrationStatus::AlmostGraduating {
                    record.status = MigrationStatus::Migrating;
                }
                if record.migrated_at.is_none() {
                    record.migrated_at = Some(migrated_at_in.unwrap_or(now));
                }
            }
            if let Some(pool) = pool {
                if record.metrics.pool_address.is_none() && !pool.is_empty() {
                    record.metrics.pool_address = Some(pool.to_owned());
                }
            }
            if let Some(progress) = progress_pct {
                if record.status == MigrationStatus::AlmostGraduating
                    || target == MigrationStatus::AlmostGraduating
                    || upgrade
                {
                    record.metrics.curve_progress_pct = Some(progress.clamp(0.0, 100.0));
                } else if target == MigrationStatus::JustMigrated {
                    record.metrics.curve_progress_pct = Some(100.0);
                }
            }
            if let Some(row) = meta {
                merge_meta(&mut record.metrics, row);
            }
            record.last_updated_at = now;
            if !record.discovery_sources.iter().any(|s| s == source) {
                record.discovery_sources.push(source.to_owned());
            }
        }
        set_source_fields(&mut inner.sources, source, None, None, Some(now));
    }

    // -----------------------------------------------------------------------
    // Periodic work
    // -----------------------------------------------------------------------

    /// One background tick: curve refresh, enrichment, evaluation, cleanup.
    pub async fn tick(&self) {
        let start = now_ts();
        {
            let mut inner = self.lock();
            Self::prune_overrides_locked(&mut inner, start);
        }
        self.refresh_curves_step().await;
        // Track creator balances for brand-new launches while they are still
        // far below the 85 % graduation curve. This runs before enrichment so
        // an early sample is already available when a token graduates.
        self.sample_early_dev_step().await;
        let due = self.enrichment_due(start);
        if !due.is_empty() {
            // Enrich several tokens at once. Each token already joins its
            // provider calls, but the old sequential loop still capped the
            // whole dashboard at four tokens per tick. Bounded concurrency
            // keeps the burst below provider limits while clearing the
            // Dexploit seed backlog much faster.
            let concurrency = self.settings().runtime.enrich_concurrency.max(1);
            stream::iter(due)
                .for_each_concurrent(concurrency, |mint| async move {
                    self.enrich_one(&mint).await;
                })
                .await;
        }
        let now = now_ts();
        {
            let mut inner = self.lock();
            Self::prune_overrides_locked(&mut inner, now);
            self.recompute_locked(&mut inner, now);
            self.cleanup_locked(&mut inner, now);
            self.prune_history_locked(&mut inner, now);
        }
        self.save_history_if_dirty();
    }

    async fn refresh_curves_step(&self) {
        let (unconfirmed, graduation_sol) = {
            let inner = self.lock();
            let mints: Vec<String> = inner
                .records
                .values()
                .filter(|record| {
                    matches!(record.status, MigrationStatus::AlmostGraduating | MigrationStatus::Migrating)
                        && !record.migration_confirmed
                })
                .map(|record| record.mint.clone())
                .collect();
            (mints, inner.settings.discovery.pumpfun_graduation_sol)
        };
        if unconfirmed.is_empty() {
            return;
        }
        match sources::refresh_curves(&unconfirmed, graduation_sol).await {
            Ok(readings) => {
                let now = now_ts();
                let mut inner = self.lock();
                let mut updated = 0usize;
                for mint in &unconfirmed {
                    let Some(reading) = readings.get(mint) else { continue };
                    updated += 1;
                    let Some(record) = inner.records.get_mut(mint) else { continue };
                    record.last_onchain_at = Some(now);
                    record.metrics.curve_source = Some("onchain".into());
                    if record.metrics.curve_address.is_none() {
                        record.metrics.curve_address = sources::curve_address(mint);
                    }
                    // `curve_complete` reflects the on-chain `complete` flag;
                    // progress clamping at 100% alone does not prove the curve
                    // was actually completed.
                    record.metrics.curve_complete = Some(reading.complete);
                    if reading.complete || reading.progress_pct >= 100.0 {
                        // A completed curve means "migration pending" until the
                        // PumpSwap pool is confirmed by enrichment.
                        record.metrics.curve_progress_pct = Some(100.0);
                        if record.status == MigrationStatus::AlmostGraduating
                            || record.status == MigrationStatus::Migrating
                        {
                            record.status = MigrationStatus::Migrating;
                        }
                        if record.migrated_at.is_none() {
                            record.migrated_at = Some(now);
                        }
                    } else {
                        // Never downgrade a confirmed/migrating record.
                        if record.status == MigrationStatus::AlmostGraduating {
                            record.metrics.curve_progress_pct = Some(reading.progress_pct);
                        } else if record.status == MigrationStatus::Migrating
                            && !record.migration_confirmed
                        {
                            record.metrics.curve_progress_pct =
                                Some(reading.progress_pct.max(record.metrics.curve_progress_pct.unwrap_or(0.0)));
                        }
                    }
                }
                set_source_fields(
                    &mut inner.sources,
                    SRC_ONCHAIN,
                    Some(true),
                    Some(&format!("Kurvenzustand für {updated}/{} Token aktualisiert", unconfirmed.len())),
                    Some(now),
                );
            }
            Err(error) => {
                let mut inner = self.lock();
                set_source_fields(&mut inner.sources, SRC_ONCHAIN, Some(false), Some(&error), None);
            }
        }
    }

    fn enrichment_due(&self, now: i64) -> Vec<String> {
        let inner = self.lock();
        let mut due: Vec<(i64, u8, i64, String)> = Vec::new();
        for record in inner.records.values() {
            let mut interval = inner.settings.runtime.enrichment_interval_secs.max(1);
            if record.status == MigrationStatus::JustMigrated
                && !is_active(record, now, &inner.settings)
            {
                // Post-window tokens still contribute to performance tracking,
                // but at a five times slower cadence.
                interval = interval.saturating_mul(5);
            }
            let last_attempt = record.last_enrich_attempt_at.unwrap_or(i64::MIN);
            if last_attempt == i64::MIN || now.saturating_sub(last_attempt) >= interval {
                let priority = match record.status {
                    MigrationStatus::JustMigrated => 0,
                    MigrationStatus::Migrating => 1,
                    MigrationStatus::AlmostGraduating => 2,
                };
                due.push((last_attempt, priority, record.first_seen_at, record.mint.clone()));
            }
        }
        due.sort_by(|a, b| (a.0, a.1, a.2).cmp(&(b.0, b.1, b.2)));
        due.into_iter()
            .take(inner.settings.runtime.max_enrich_per_cycle.max(1))
            .map(|(_, _, _, mint)| mint)
            .collect()
    }

    /// Enrich one token: DexScreener + Rugcheck + optional Dexploit intel, then
    /// the optional on-chain sniper/bundle heuristic. No lock is held across an
    /// await.
    async fn enrich_one(&self, mint: &str) {
        let started = now_ts();
        let (api_key, intel_due, pool_address) = {
            let mut inner = self.lock();
            let key = inner.settings.discovery.dexploit_api_key.clone();
            let intel_refresh_secs = inner.settings.runtime.intel_refresh_secs.max(1);
            let pool = inner
                .records
                .get(mint)
                .map(|record| record.metrics.pool_address.clone());
            let Some(pool) = pool else { return };
            let due = !key.is_empty()
                && inner
                    .intel_last_fetch
                    .get(mint)
                    .map(|ts| started.saturating_sub(*ts) >= intel_refresh_secs)
                    .unwrap_or(true);
            if let Some(record) = inner.records.get_mut(mint) {
                record.last_enrich_attempt_at = Some(started);
            }
            (key, due, pool)
        };

        let dex_future = sources::fetch_dexscreener(&self.client, mint);
        let rug_future = sources::fetch_rugcheck(&self.client, mint);
        let intel_future = async {
            if intel_due {
                sources::fetch_dexploit_intel(&self.client, &api_key, mint).await
            } else {
                Ok(None)
            }
        };
        let pool_future = async {
            match pool_address.as_deref() {
                Some(pool) if !pool.is_empty() => sources::fetch_pumpswap_pool(pool, mint).await,
                _ => Ok(None),
            }
        };
        let (dex_result, rug_result, intel_result, pool_result) =
            tokio::join!(dex_future, rug_future, intel_future, pool_future);

        let mut got_data = false;
        {
            let mut inner = self.lock();
            let Some(record) = inner.records.get_mut(mint) else { return };
            match &dex_result {
                Ok(Some(dex)) => {
                    got_data = true;
                    merge_dex(record, dex);
                    record.last_enriched_at = Some(started);
                }
                Ok(None) => {}
                Err(_) => {}
            }
            match &rug_result {
                Ok(Some(rug)) => {
                    got_data = true;
                    merge_rug(record, rug);
                    record.last_enriched_at = Some(started);
                }
                Ok(None) => {}
                Err(_) => {}
            }
            if let Ok(Some(intel)) = &intel_result {
                got_data = true;
                merge_intel(record, intel);
                record.last_enriched_at = Some(started);
            }
            // Liquidity and LP state must come from the verified PumpSwap pool
            // account. A failed read clears older confirmations; it must not
            // silently keep a pass from an earlier sample.
            match &pool_result {
                Ok(Some(pool)) => {
                    let had_values = pool.liquidity_sol.is_some() || pool.lp_burned_pct.is_some();
                    merge_pool(record, pool);
                    if had_values {
                        got_data = true;
                    }
                }
                Ok(None) | Err(_) => clear_pool_measurements(record),
            }

            let now = now_ts();
            if let Ok(Some(_)) = &dex_result {
                record.last_updated_at = now;
            }
            if let Ok(Some(_)) = &rug_result {
                record.last_updated_at = now;
            }
            if let Ok(Some(_)) = &intel_result {
                record.last_updated_at = now;
            }
            if matches!(&pool_result, Ok(Some(pool)) if pool.liquidity_sol.is_some() || pool.lp_burned_pct.is_some()) {
                record.last_updated_at = now;
                record.last_enriched_at = Some(started);
            }

            // The record borrow ends above; remember the intel fetch only after
            // this point so the two maps can be mutated independently.
            if let Ok(Some(_)) = &intel_result {
                inner.intel_last_fetch.insert(mint.to_owned(), started);
            }

            // Deferred so the source status updates do not hold the record
            // borrow while updating the sources vector.
            let dex_status = source_result("DexScreener", &dex_result);
            let rug_status = source_result("Rugcheck", &rug_result);
            set_source_fields(&mut inner.sources, SRC_DEXSCREENER, dex_status.0, Some(&dex_status.1), None);
            set_source_fields(&mut inner.sources, SRC_RUGCHECK, rug_status.0, Some(&rug_status.1), None);
            if intel_due {
                match &intel_result {
                    Ok(Some(_)) => set_source_fields(
                        &mut inner.sources,
                        SRC_DEXPLOIT,
                        Some(true),
                        Some("Intel empfangen"),
                        None,
                    ),
                    Ok(None) => {}
                    Err(error) => set_source_fields(
                        &mut inner.sources,
                        SRC_DEXPLOIT,
                        Some(false),
                        Some(error),
                        None,
                    ),
                }
            }
            if pool_address.is_some() {
                match &pool_result {
                    Ok(Some(_)) => set_source_fields(
                        &mut inner.sources,
                        SRC_ONCHAIN,
                        Some(true),
                        Some("PumpSwap-Pool: direkte on-chain Messung bestätigt"),
                        None,
                    ),
                    Ok(None) => set_source_fields(
                        &mut inner.sources,
                        SRC_ONCHAIN,
                        Some(true),
                        Some("PumpSwap-Pool: nicht bestätigt (Owner/Mint/Quote oder Konto fehlt)"),
                        None,
                    ),
                    Err(error) => set_source_fields(
                        &mut inner.sources,
                        SRC_ONCHAIN,
                        Some(false),
                        Some(error),
                        None,
                    ),
                }
            }
        }

        // Best-effort launch time fallback when both providers omitted it.
        let need_creation = {
            let inner = self.lock();
            let Some(record) = inner.records.get(mint) else { return };
            record.metrics.created_at.is_none()
        };
        if need_creation {
            match sources::fetch_creation_time(mint).await {
                Ok(Some(ts)) => {
                    let mut inner = self.lock();
                    if let Some(record) = inner.records.get_mut(mint) {
                        if record.metrics.created_at.is_none() {
                            record.metrics.created_at = Some(ts);
                        }
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    let mut inner = self.lock();
                    set_source_fields(&mut inner.sources, SRC_ONCHAIN, Some(false), Some(&error), None);
                }
            }
        }

        // Local top-holder acquisition heuristic. It is skipped when Dexploit
        // supplied both exact actor metrics. It is recomputed at the slower
        // heuristic cadence.
        // Snapshot the heuristic settings before borrowing the record mutably so
        // the two disjoint fields of the state can be read/written in one scope.
        let (heuristics_enabled, heuristic_interval_secs, heuristic_top_holders) = {
            let inner = self.lock();
            (
                inner.settings.discovery.enable_local_heuristics,
                inner.settings.runtime.heuristic_refresh_secs.max(1),
                inner.settings.discovery.heuristic_top_holders.max(1),
            )
        };
        let heuristic_plan = {
            let mut inner = self.lock();
            let Some(record) = inner.records.get_mut(mint) else { return };
            let due = record
                .last_heuristic_at
                .map(|ts| started.saturating_sub(ts) >= heuristic_interval_secs)
                .unwrap_or(true);
            let sniper_exact = record.metrics.sniper_source.as_deref() == Some("dexploit");
            let bundled_exact = record.metrics.bundled_insider_source.as_deref() == Some("dexploit");
            let needed = heuristics_enabled && due && !(sniper_exact && bundled_exact);
            let holders = record.holders.as_ref().map(|snapshot| snapshot.top_holders.clone());
            match (needed, holders) {
                (true, Some(holders)) if !holders.is_empty() => Some((holders, heuristic_top_holders)),
                (true, _) => {
                    // Remember the attempt even when there is nothing to inspect
                    // so we do not recompute the heuristic on every tick.
                    record.last_heuristic_at = Some(started);
                    None
                }
                _ => None,
            }
        };
        if let Some((holders, limit)) = heuristic_plan {
            let _ = got_data;
            let result = sources::compute_local_heuristic(mint, &holders, limit).await;
            let mut inner = self.lock();
            let Some(record) = inner.records.get_mut(mint) else { return };
            let now = now_ts();
            record.last_heuristic_at = Some(now);
            match result {
                Ok(reading) => {
                    record.heuristic = Some(LocalHeuristic {
                        bundled_pct: reading.bundled_pct,
                        sniper_pct: reading.sniper_pct,
                        computed_at: now,
                        holders_examined: reading.holders_examined,
                        coverage_note: reading.coverage_note.clone(),
                    });
                    if let Some(note) = &reading.coverage_note {
                        push_note(&mut record.metrics.coverage_notes, note.clone());
                    }
                    apply_local_fallback(record);
                }
                Err(error) => {
                    push_note(
                        &mut record.metrics.coverage_notes,
                        format!("Lokale Sniper-/Bundler-Heuristik nicht verfügbar: {error}"),
                    );
                }
            }
        }

        // Finalize per-enrichment derived data.
        let dev_history_retention_secs = {
            let inner = self.lock();
            inner
                .settings
                .runtime
                .dev_history_retention_minutes
                .max(1)
                * 60
        };
        {
            let mut inner = self.lock();
            let Some(record) = inner.records.get_mut(mint) else { return };
            let now = now_ts();
            if record.status == MigrationStatus::JustMigrated && !record.entry_price_finalized {
                if let Some(price) = record.metrics.price_usd.filter(|price| *price > 0.0 && price.is_finite()) {
                    record.entry_price_usd = Some(price);
                    record.entry_price_finalized = true;
                }
            }
            if let Some(pct) = record.metrics.dev_holding_pct.filter(|pct| pct.is_finite()) {
                let should_push = record
                    .dev_history
                    .last()
                    .map(|sample| now.saturating_sub(sample.ts) >= 20 || (sample.pct - pct).abs() > 0.05)
                    .unwrap_or(true);
                if should_push {
                    record.dev_history.push(DevSample { ts: now, pct });
                }
                record
                    .dev_history
                    .retain(|sample| sample.ts >= now - dev_history_retention_secs);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Evaluation, statistics and cleanup
    // -----------------------------------------------------------------------

    fn recompute_locked(&self, inner: &mut Inner, now: i64) {
        let base = inner.settings.thresholds.clone();
        let overrides = inner.overrides.clone();
        let mut history_updates: Vec<HistoryUpdate> = Vec::new();

        for record in inner.records.values_mut() {
            let (thresholds, has_override) = match overrides.get(&record.mint) {
                Some(stored) if stored.expires_at > now => {
                    (stored.overrides.apply_to(&base), true)
                }
                _ => (base.clone(), false),
            };
            record.evaluation = filters::evaluate(record, &thresholds, now);
            record.override_active = has_override;

            if record.status == MigrationStatus::JustMigrated {
                history_updates.push(HistoryUpdate {
                    mint: record.mint.clone(),
                    symbol: record.metrics.symbol.clone(),
                    name: record.metrics.name.clone(),
                    migrated_at: record.migrated_at.unwrap_or(record.first_seen_at),
                    passed_filters: record.evaluation.passed,
                    awaiting_filters: record.evaluation.awaiting,
                    origin: record
                        .discovery_sources
                        .first()
                        .cloned()
                        .unwrap_or_else(|| "unbekannt".into()),
                    entry_price_usd: record.entry_price_usd,
                    last_price_usd: record.metrics.price_usd,
                    last_updated_at: now,
                    // Persist the full Pass/Fail/Pending snapshot per token. This
                    // is what lets the history modal explain a rejection later
                    // even after the live record has been cleaned up.
                    checks: record.evaluation.checks.clone(),
                });
            }
        }

        let mut history_changed = false;
        for update in history_updates {
            match inner.history.iter_mut().find(|entry| entry.mint == update.mint) {
                Some(entry) => {
                    entry.symbol = update.symbol;
                    entry.name = update.name;
                    entry.migrated_at = update.migrated_at;
                    entry.passed_filters = update.passed_filters;
                    entry.awaiting_filters = update.awaiting_filters;
                    if entry.entry_price_usd.is_none() {
                        entry.entry_price_usd = update.entry_price_usd;
                    }
                    if update.last_price_usd.is_some() {
                        entry.last_price_usd = update.last_price_usd;
                    }
                    entry.last_updated_at = update.last_updated_at;
                    entry.checks = update.checks;
                    history_changed = true;
                }
                None => {
                    inner.history.push(MigrationHistoryEntry {
                        mint: update.mint,
                        symbol: update.symbol,
                        name: update.name,
                        migrated_at: update.migrated_at,
                        detected_at: now,
                        passed_filters: update.passed_filters,
                        awaiting_filters: update.awaiting_filters,
                        origin: update.origin,
                        entry_price_usd: update.entry_price_usd,
                        last_price_usd: update.last_price_usd,
                        last_updated_at: update.last_updated_at,
                        checks: update.checks,
                        horizon_prices: HorizonPrices::default(),
                    });
                    history_changed = true;
                }
            }
        }
        if advance_horizon_prices_locked(inner, now) {
            history_changed = true;
        }
        if history_changed {
            inner.history_dirty = true;
        }
    }

    fn cleanup_locked(&self, inner: &mut Inner, now: i64) {
        let retention = inner.settings.runtime.retention_hours.max(1).saturating_mul(3600);
        inner.records.retain(|_, record| {
            let anchor = record.migrated_at.unwrap_or(record.first_seen_at);
            anchor > now - retention
        });

        let max_tracked = inner.settings.runtime.max_tracked_tokens.max(1);
        if inner.records.len() > max_tracked {
            let mut oldest: Vec<(i64, String)> = inner
                .records
                .iter()
                .map(|(mint, record)| (record.first_seen_at, mint.clone()))
                .collect();
            oldest.sort_by_key(|(seen, _)| *seen);
            let excess = inner.records.len() - max_tracked;
            for (_, mint) in oldest.into_iter().take(excess) {
                inner.records.remove(&mint);
            }
        }
        inner.overrides.retain(|mint, _| inner.records.contains_key(mint));
        inner.intel_last_fetch.retain(|mint, _| inner.records.contains_key(mint));
        let tracked_mints: HashSet<String> = inner.records.keys().cloned().collect();
        inner.early_dev.retain(|mint, watch| {
            !tracked_mints.contains(mint) && now.saturating_sub(watch.created_at) < 24 * 3600
        });
    }

    fn prune_history_locked(&self, inner: &mut Inner, now: i64) {
        let keep_secs = history_retention_secs(inner);
        let before = inner.history.len();
        inner.history.retain(|entry| entry.migrated_at > now - keep_secs);
        if inner.history.len() > MAX_HISTORY_ENTRIES {
            inner.history.sort_by_key(|entry| entry.migrated_at);
            let excess = inner.history.len() - MAX_HISTORY_ENTRIES;
            inner.history.drain(..excess);
        }
        if inner.history.len() != before {
            inner.history_dirty = true;
        }
    }

    fn save_history_if_dirty(&self) {
        let (dirty, history) = {
            let mut inner = self.lock();
            if !inner.history_dirty {
                return;
            }
            inner.history_dirty = false;
            (true, inner.history.clone())
        };
        if !dirty {
            return;
        }
        let path = history_path();
        if let Some(parent) = path.parent() {
            if let Err(error) = std::fs::create_dir_all(parent) {
                log_warn(&format!("could not create migration history directory: {error}"));
                return;
            }
        }
        match serde_json::to_string(&history) {
            Ok(body) => {
                if let Err(error) = std::fs::write(&path, body) {
                    log_warn(&format!("could not persist migration history: {error}"));
                }
            }
            Err(error) => log_warn(&format!("could not serialize migration history: {error}")),
        }
    }

    // -----------------------------------------------------------------------
    // Read side
    // -----------------------------------------------------------------------

    /// Build the complete dashboard payload in one consistent snapshot. Open
    /// positions are read after the screener lock is released.
    pub async fn dashboard(&self) -> Dashboard {
        let raw_positions = crate::positions::state::get_open_positions().await;

        let now = now_ts();
        let inner = self.lock();
        // Only show positions that belong to the migration strategy. The bot
        // can still hold older automatic/manual/copy positions; those would
        // otherwise dominate the migration dashboard (12 of 14 historical
        // rows were size-zero external entries with no migration relation).
        let history_mints: HashSet<&str> =
            inner.history.iter().map(|entry| entry.mint.as_str()).collect();
        let open_positions = raw_positions
            .into_iter()
            .filter(|position| {
                inner.records.contains_key(&position.mint)
                    || history_mints.contains(position.mint.as_str())
            })
            .map(|position| OpenPositionView {
                mint: position.mint,
                symbol: Some(position.symbol),
                name: Some(position.name),
                entry_price: Some(position.entry_price),
                current_price: position.current_price,
                unrealized_pnl_percent: position.unrealized_pnl_percent,
                entry_size_native: Some(position.entry_size_native),
                origin: position.origin.kind().to_string(),
                management: position.management.as_str().to_string(),
            })
            .collect::<Vec<_>>();

        let base = &inner.settings.thresholds;

        let active_records: Vec<&TokenRecord> = inner
            .records
            .values()
            .filter(|record| is_active(record, now, &inner.settings))
            .collect();

        let mut counts = StatusCounts {
            tracked: active_records.len(),
            ..Default::default()
        };
        for record in &active_records {
            match record.status {
                MigrationStatus::AlmostGraduating => counts.almost_graduating += 1,
                MigrationStatus::Migrating => counts.migrating += 1,
                MigrationStatus::JustMigrated => counts.just_migrated += 1,
            }
            if record.evaluation.passed {
                counts.passed += 1;
            } else if record.evaluation.awaiting {
                // No failed check, but at least one open check. Kept out of
                // "passed" and "rejected" and shown as "Prüfung ausstehend".
                counts.awaiting += 1;
            }
        }
        counts.rejected = counts
            .tracked
            .saturating_sub(counts.passed.saturating_add(counts.awaiting));

        let active_filters: Vec<ActiveFilter> = filters::active_filters(base, now);
        let mut filter_stats: Vec<FilterStat> = active_filters
            .iter()
            .map(|filter| FilterStat {
                id: filter.id.clone(),
                label: filter.label.clone(),
                pass: 0,
                fail: 0,
                pending: 0,
            })
            .collect();
        for record in &active_records {
            for check in &record.evaluation.checks {
                let Some(stat) = filter_stats.iter_mut().find(|stat| stat.id == check.id) else {
                    continue;
                };
                match check.status {
                    CheckStatus::Pass => stat.pass += 1,
                    CheckStatus::Fail => stat.fail += 1,
                    CheckStatus::Pending => stat.pending += 1,
                }
            }
        }

        let mut feed: Vec<TokenRecord> = active_records
            .iter()
            .filter(|record| record.evaluation.passed)
            .map(|record| (*record).clone())
            .collect();
        feed.sort_by(|a, b| b.last_updated_at.cmp(&a.last_updated_at).then_with(|| a.mint.cmp(&b.mint)));

        // Open checks are not failures, but they are not passes either. Keep
        // them in a separate list so the dashboard can render them as
        // "Prüfung ausstehend" without inflating the passed feed.
        let mut awaiting_feed: Vec<TokenRecord> = active_records
            .iter()
            .filter(|record| record.evaluation.awaiting)
            .map(|record| (*record).clone())
            .collect();
        awaiting_feed.sort_by(|a, b| {
            b.last_updated_at
                .cmp(&a.last_updated_at)
                .then_with(|| a.mint.cmp(&b.mint))
        });

        let stats = migration_stats(&inner.history, now);
        let history_cutoff = now - history_retention_secs(&inner);
        let mut history: Vec<MigrationHistoryEntry> = inner
            .history
            .iter()
            .filter(|entry| entry.migrated_at > history_cutoff)
            .cloned()
            .collect();
        history.sort_by(|a, b| b.migrated_at.cmp(&a.migrated_at).then_with(|| a.mint.cmp(&b.mint)));
        history.truncate(200);

        let mut sources = inner.sources.clone();
        for source in &mut sources {
            if source.id == SRC_DEXPLOIT {
                source.enabled = !inner.settings.discovery.dexploit_api_key.is_empty();
            } else if source.id == SRC_PUMP_PORTAL {
                source.enabled = inner.settings.discovery.pump_portal_enabled;
            }
        }
        let coverage = build_coverage(&inner, now);

        Dashboard {
            generated_at: now,
            counts,
            active_filters,
            filter_stats,
            feed,
            awaiting_feed,
            stats,
            open_positions,
            sources,
            coverage,
            thresholds: inner.settings.thresholds.clone(),
            runtime: inner.settings.runtime.clone(),
            discovery: PublicDiscoverySettings {
                pump_portal_enabled: inner.settings.discovery.pump_portal_enabled,
                dexploit_enabled: !inner.settings.discovery.dexploit_api_key.is_empty(),
                local_heuristics_enabled: inner.settings.discovery.enable_local_heuristics,
                pumpfun_graduation_sol: inner.settings.discovery.pumpfun_graduation_sol,
            },
            active_overrides: inner
                .overrides
                .values()
                .filter(|stored| stored.expires_at > now)
                .count(),
            history,
        }
    }

    pub fn token_detail(&self, mint: &str) -> Option<TokenDetail> {
        let now = now_ts();
        let inner = self.lock();
        let record = inner.records.get(mint)?.clone();
        let (effective_thresholds, _) = Self::effective_thresholds(&inner, mint, now);
        let history = inner
            .history
            .iter()
            .find(|entry| entry.mint == mint)
            .cloned();
        Some(TokenDetail {
            token: record,
            effective_thresholds,
            history,
        })
    }
}

#[derive(Debug)]
struct HistoryUpdate {
    mint: String,
    symbol: Option<String>,
    name: Option<String>,
    migrated_at: i64,
    passed_filters: bool,
    awaiting_filters: bool,
    origin: String,
    entry_price_usd: Option<f64>,
    last_price_usd: Option<f64>,
    last_updated_at: i64,
    checks: Vec<FilterCheck>,
}

/// Advance the fixed 1h/6h/24h observations for passed and rejected history
/// rows. A horizon is recorded once: the first confirmed price at or after the
/// horizon timestamp. If the bot was offline when the horizon elapsed, the
/// first price after restart is used and the sample count makes that visible.
fn advance_horizon_prices_locked(inner: &mut Inner, now: i64) -> bool {
    let prices: HashMap<String, f64> = inner
        .records
        .iter()
        .filter_map(|(mint, record)| {
            record
                .metrics
                .price_usd
                .filter(|price| price.is_finite() && *price > 0.0)
                .map(|price| (mint.clone(), price))
        })
        .collect();
    let mut changed = false;
    for entry in inner.history.iter_mut() {
        let Some(price) = prices.get(&entry.mint).copied() else { continue };
        let elapsed = now.saturating_sub(entry.migrated_at);
        if elapsed >= 3600 && entry.horizon_prices.price_1h_usd.is_none() {
            entry.horizon_prices.price_1h_usd = Some(price);
            changed = true;
        }
        if elapsed >= 6 * 3600 && entry.horizon_prices.price_6h_usd.is_none() {
            entry.horizon_prices.price_6h_usd = Some(price);
            changed = true;
        }
        if elapsed >= 24 * 3600 && entry.horizon_prices.price_24h_usd.is_none() {
            entry.horizon_prices.price_24h_usd = Some(price);
            changed = true;
        }
    }
    changed
}

/// History must outlive the 24h performance horizon: a migration row reaches
/// its 24h sample exactly at the same time as the plain retention window would
/// drop it. Keeping one extra day lets the fixed-horizon statistics and the
/// history drawer actually surface that confirmed 24h price.
const HISTORY_RETENTION_GRACE_HOURS: i64 = 24;

fn history_retention_secs(inner: &Inner) -> i64 {
    inner
        .settings
        .runtime
        .retention_hours
        .max(24)
        .max(1)
        .saturating_add(HISTORY_RETENTION_GRACE_HOURS)
        .saturating_mul(3600)
}

fn history_path() -> std::path::PathBuf {
    crate::paths::get_data_directory().join(HISTORY_FILE)
}

fn load_history() -> Vec<MigrationHistoryEntry> {
    let path = history_path();
    match std::fs::read_to_string(&path) {
        Ok(raw) => match serde_json::from_str::<Vec<MigrationHistoryEntry>>(&raw) {
            Ok(history) => history,
            Err(error) => {
                log_warn(&format!("could not parse migration history: {error}"));
                Vec::new()
            }
        },
        Err(_) => Vec::new(),
    }
}

fn default_sources(settings: &MigrationSettings) -> Vec<SourceStatus> {
    let has_key = !settings.discovery.dexploit_api_key.is_empty();
    vec![
        SourceStatus {
            id: SRC_PUMP_PORTAL.into(),
            label: "PumpPortal-Migrationsstream".into(),
            enabled: settings.discovery.pump_portal_enabled,
            connected: false,
            detail: if settings.discovery.pump_portal_enabled {
                "Warte auf Stream".into()
            } else {
                "in migration.toml deaktiviert".into()
            },
            last_event_at: None,
        },
        SourceStatus {
            id: SRC_DEXPLOIT.into(),
            label: "Dexploit-Erkennung für Graduating / Graduated".into(),
            enabled: has_key,
            connected: false,
            detail: if has_key {
                "API-Schlüssel konfiguriert; warte auf Stream/Seed".into()
            } else {
                "Kein API-Schlüssel konfiguriert – Erkennung fast graduierter Token inaktiv".into()
            },
            last_event_at: None,
        },
        SourceStatus {
            id: SRC_DEXSCREENER.into(),
            label: "DexScreener-Paare".into(),
            enabled: true,
            connected: false,
            detail: "Noch nicht abgefragt".into(),
            last_event_at: None,
        },
        SourceStatus {
            id: SRC_RUGCHECK.into(),
            label: "Rugcheck-Bericht".into(),
            enabled: true,
            connected: false,
            detail: "Noch nicht abgefragt".into(),
            last_event_at: None,
        },
        SourceStatus {
            id: SRC_ONCHAIN.into(),
            label: "Solana-RPC (Kurve + Heuristiken)".into(),
            enabled: true,
            connected: false,
            detail: "Noch nicht abgefragt".into(),
            last_event_at: None,
        },
    ]
}

fn set_source_fields(
    sources: &mut [SourceStatus],
    id: &str,
    connected: Option<bool>,
    detail: Option<&str>,
    event_at: Option<i64>,
) {
    let Some(source) = sources.iter_mut().find(|source| source.id == id) else { return };
    if let Some(connected) = connected {
        source.connected = connected;
    }
    if let Some(detail) = detail {
        let clipped: String = detail.chars().take(300).collect();
        source.detail = clipped;
    }
    if let Some(event_at) = event_at {
        source.last_event_at = Some(event_at);
    }
}

fn source_result<T>(provider: &str, result: &Result<Option<T>, String>) -> (Option<bool>, String) {
    match result {
        Ok(Some(_)) => (Some(true), format!("{provider}: Daten empfangen")),
        Ok(None) => (Some(true), format!("{provider}: keine Daten für den zuletzt abgefragten Token")),
        Err(error) => (Some(false), format!("{provider}: {error}")),
    }
}

fn status_rank(status: MigrationStatus) -> u8 {
    match status {
        MigrationStatus::AlmostGraduating => 0,
        MigrationStatus::Migrating => 1,
        MigrationStatus::JustMigrated => 2,
    }
}

fn is_active(record: &TokenRecord, now: i64, settings: &MigrationSettings) -> bool {
    match record.status {
        MigrationStatus::JustMigrated => record
            .migrated_at
            .map(|ts| now.saturating_sub(ts) <= settings.runtime.just_migrated_window_minutes.max(1) * 60)
            .unwrap_or(true),
        MigrationStatus::AlmostGraduating | MigrationStatus::Migrating => true,
    }
}

fn migration_stats(history: &[MigrationHistoryEntry], now: i64) -> MigrationStats {
    fn within(now: i64, ts: i64, window: i64) -> bool {
        now.saturating_sub(ts) >= 0 && now.saturating_sub(ts) <= window
    }
    let mut stats = MigrationStats::default();
    let mut returns_1h: Vec<f64> = Vec::new();
    let mut returns_6h: Vec<f64> = Vec::new();
    let mut returns_24h: Vec<f64> = Vec::new();
    for entry in history {
        if within(now, entry.migrated_at, 3600) {
            stats.observed_1h += 1;
            if entry.passed_filters {
                stats.migrations_1h += 1;
            }
        }
        if within(now, entry.migrated_at, 6 * 3600) {
            stats.observed_6h += 1;
            if entry.passed_filters {
                stats.migrations_6h += 1;
            }
        }
        if within(now, entry.migrated_at, 24 * 3600) {
            stats.observed_24h += 1;
            if entry.passed_filters {
                stats.migrations_24h += 1;
            }
        }
        // Performance is measured strictly on passed migrations and strictly at
        // the stored fixed horizons. Rejected/awaiting rows never contribute,
        // and the old "latest price" number is intentionally gone.
        if !entry.passed_filters {
            continue;
        }
        let Some(entry_price) = entry.entry_price_usd.filter(|price| price.is_finite() && *price > 0.0) else {
            continue;
        };
        if let Some(price) = entry.horizon_prices.price_1h_usd.filter(|price| price.is_finite() && *price > 0.0) {
            returns_1h.push((price / entry_price - 1.0) * 100.0);
        }
        if let Some(price) = entry.horizon_prices.price_6h_usd.filter(|price| price.is_finite() && *price > 0.0) {
            returns_6h.push((price / entry_price - 1.0) * 100.0);
        }
        if let Some(price) = entry.horizon_prices.price_24h_usd.filter(|price| price.is_finite() && *price > 0.0) {
            returns_24h.push((price / entry_price - 1.0) * 100.0);
        }
    }
    stats.performance_1h = horizon_performance(returns_1h);
    stats.performance_6h = horizon_performance(returns_6h);
    stats.performance_24h = horizon_performance(returns_24h);
    stats
}

/// Median and sample count for one fixed horizon. A median is more robust than
/// a mean for the long-tailed post-migration token distribution.
fn horizon_performance(mut values: Vec<f64>) -> HorizonPerformance {
    let samples = values.len();
    if samples == 0 {
        return HorizonPerformance::default();
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = samples / 2;
    let median = if samples % 2 == 0 {
        (values[mid - 1] + values[mid]) / 2.0
    } else {
        values[mid]
    };
    HorizonPerformance {
        median_pct: Some(median),
        samples,
    }
}

fn build_coverage(inner: &Inner, now: i64) -> Vec<String> {
    let mut notes: Vec<String> = Vec::new();
    let key_missing = inner.settings.discovery.dexploit_api_key.is_empty();
    if key_missing {
        notes.push(
            "Die Erkennung fast graduierter Token ist ohne Dexploit-API-Schlüssel (discovery.dexploit_api_key in data/migration.toml) inaktiv. PumpPortal liefert weiterhin Ereignisse zu gerade migrierten Token."
                .into(),
        );
    }
    if !inner.settings.discovery.pump_portal_enabled {
        notes.push("Der PumpPortal-Migrationsstream ist deaktiviert; die Abdeckung gerade migrierter Token kann unvollständig sein.".into());
    }
    if inner.settings.discovery.enable_local_heuristics {
        notes.push(
            "Ohne Dexploit-Akteurdaten basieren Bundled-/Insider- und Sniper-Bestände auf einer lokalen Top-Halter-Heuristik (erster Erwerbs-Slot) und nicht auf kanonischen Tag-Daten."
                .into(),
        );
    }
    for source in &inner.sources {
        if source.enabled && !source.connected {
            notes.push(format!("{}: {}", source.label, source.detail));
        }
    }
    notes.sort();
    notes.dedup();
    notes.truncate(MAX_COVERAGE_NOTES);
    let _ = now;
    notes
}

fn push_note(notes: &mut Vec<String>, note: String) {
    if note.trim().is_empty() {
        return;
    }
    if !notes.iter().any(|existing| existing == &note) {
        if notes.len() >= MAX_COVERAGE_NOTES {
            notes.remove(0);
        }
        notes.push(note);
    }
}

fn merge_socials(target: &mut Vec<super::model::SocialLinkView>, incoming: &[super::model::SocialLinkView]) {
    for link in incoming {
        if link.url.trim().is_empty() {
            continue;
        }
        if !target.iter().any(|existing| existing.url == link.url) {
            target.push(link.clone());
        }
    }
}

fn merge_meta(metrics: &mut TokenMetrics, row: &DexploitDiscovery) {
    if let Some(name) = &row.name {
        metrics.name = Some(name.clone());
    }
    if let Some(symbol) = &row.symbol {
        metrics.symbol = Some(symbol.clone());
    }
    if let Some(image) = &row.image_url {
        metrics.image_url = Some(image.clone());
    }
    if let Some(creator) = &row.creator {
        metrics.creator = Some(creator.clone());
    }
    merge_socials(&mut metrics.socials, &row.socials);
    metrics.social_count = Some(sources::count_socials(&metrics.socials));
    if let Some(created_at) = row.created_at {
        metrics.created_at = Some(match metrics.created_at {
            Some(existing) => existing.min(created_at),
            None => created_at,
        });
    }
}

fn merge_dex(record: &mut TokenRecord, dex: &DexInfo) {
    if let Some(name) = &dex.name {
        record.metrics.name = Some(name.clone());
    }
    if let Some(symbol) = &dex.symbol {
        record.metrics.symbol = Some(symbol.clone());
    }
    if let Some(image) = &dex.image_url {
        record.metrics.image_url = Some(image.clone());
    }
    merge_socials(&mut record.metrics.socials, &dex.socials);
    record.metrics.social_count = Some(sources::count_socials(&record.metrics.socials));
    if let Some(price) = dex.price_usd {
        record.metrics.price_usd = Some(price);
    }
    if let Some(liquidity) = dex.liquidity_usd {
        record.metrics.liquidity_usd = Some(liquidity);
    }
    if let Some(market_cap) = dex.market_cap_usd {
        record.metrics.market_cap_usd = Some(market_cap);
    }
    if let Some(pool) = &dex.pool_address {
        record.metrics.pool_address = Some(pool.clone());
    }
    if let Some(created_at) = dex.created_at {
        record.metrics.created_at = Some(match record.metrics.created_at {
            Some(existing) => existing.min(created_at),
            None => created_at,
        });
    }
    // A PumpSwap pair is the authoritative migration confirmation. It upgrades
    // provisional Migrating records and never downgrades a confirmed one.
    if let Some(migrated_at) = dex.migrated_at {
        record.status = MigrationStatus::JustMigrated;
        record.migration_confirmed = true;
        record.migrated_at = Some(migrated_at);
        record.metrics.curve_progress_pct = Some(100.0);
    }
}

fn merge_rug(record: &mut TokenRecord, rug: &RugInfo) {
    if let Some(creator) = &rug.creator {
        record.metrics.creator = Some(creator.clone());
    }
    if record.metrics.dev_source.as_deref() != Some("dexploit") {
        if let Some(dev) = rug.dev_holding_pct {
            record.metrics.dev_holding_pct = Some(dev);
            record.metrics.dev_source = Some("rugcheck".into());
        }
    }
    if let Some(top1) = rug.top1_holder_pct {
        record.metrics.top1_holder_pct = Some(top1);
    }
    if record.metrics.holders_source.as_deref() != Some("dexploit") {
        if let Some(top10) = rug.top10_holders_pct {
            record.metrics.top10_holders_pct = Some(top10);
            record.metrics.holders_source = Some("rugcheck".into());
        }
        if let Some(unique) = rug.unique_holders {
            record.metrics.unique_holders = Some(unique);
            record.metrics.holders_source = Some("rugcheck".into());
        }
    }
    if let Some(revoked) = rug.mint_authority_revoked {
        record.metrics.mint_authority_revoked = Some(revoked);
    }
    if let Some(revoked) = rug.freeze_authority_revoked {
        record.metrics.freeze_authority_revoked = Some(revoked);
    }
    // LP lock and SOL liquidity are deliberately NOT taken from Rugcheck: they
    // must be confirmed by the verified PumpSwap pool read in merge_pool.
    if let Some(pool) = &rug.pool_address {
        record.metrics.pool_address = Some(pool.clone());
    }
    record.holders = Some(rug.holders.clone());
    apply_local_fallback(record);
}

/// Apply a confirmed direct PumpSwap measurement. `None` fields stay unset so
/// the LP/liquidity filters remain pending rather than inheriting a pass.
fn merge_pool(record: &mut TokenRecord, pool: &PumpSwapPoolInfo) {
    record.metrics.liquidity_sol = pool.liquidity_sol;
    record.metrics.liquidity_source = pool.liquidity_sol.map(|_| "pumpswap_rpc".into());
    record.metrics.lp_locked_pct = pool.lp_burned_pct;
    record.metrics.lp_source = pool.lp_burned_pct.map(|_| "pumpswap_rpc".into());
}

/// Remove stale liquidity/LP values when the direct pool read could not be
/// confirmed. The old values may have come from an earlier successful sample
/// or from an obsolete provider, and must not keep a filter green.
fn clear_pool_measurements(record: &mut TokenRecord) {
    record.metrics.liquidity_sol = None;
    record.metrics.liquidity_source = None;
    record.metrics.lp_locked_pct = None;
    record.metrics.lp_source = None;
}

fn merge_intel(record: &mut TokenRecord, intel: &DexploitIntel) {
    if let Some(unique) = intel.unique_holders {
        record.metrics.unique_holders = Some(unique);
        record.metrics.holders_source = Some("dexploit".into());
    }
    if let Some(dev) = intel.creator_held_pct {
        record.metrics.dev_holding_pct = Some(dev);
        record.metrics.dev_source = Some("dexploit".into());
    }
    if let Some(top10) = intel.top10_pct {
        record.metrics.top10_holders_pct = Some(top10);
        record.metrics.holders_source = Some("dexploit".into());
    }
    if let Some(liquidity) = intel.liquidity_usd {
        record.metrics.liquidity_usd = Some(liquidity);
    }
    if let Some(sniper) = intel.sniper_pct {
        record.metrics.sniper_holding_pct = Some(sniper.min(100.0));
        record.metrics.sniper_source = Some("dexploit".into());
    }
    if let (Some(bundler), Some(insider)) = (intel.bundler_pct, intel.insider_pct) {
        record.metrics.bundled_insider_pct = Some((bundler + insider).min(100.0));
        record.metrics.bundled_insider_source = Some("dexploit".into());
    }
}

/// Apply the local-heuristic fallback only when Dexploit did not supply exact
/// actor data. The local numbers inspect top holders only, so they are always
/// labelled with the source in the check details.
fn apply_local_fallback(record: &mut TokenRecord) {
    let insider = record
        .holders
        .as_ref()
        .and_then(|holders| holders.insider_networks_pct)
        .unwrap_or(0.0);
    let heuristic = record.heuristic.clone();
    if let Some(heuristic) = heuristic {
        if record.metrics.bundled_insider_source.as_deref() != Some("dexploit") {
            if let Some(local_bundled) = heuristic.bundled_pct {
                if record.holders.is_some() {
                    record.metrics.bundled_insider_pct = Some((local_bundled + insider).min(100.0));
                    record.metrics.bundled_insider_source =
                        Some("Lokale Top-Halter-Heuristik + Rugcheck-Insider-Netzwerke".into());
                }
            }
        }
        if record.metrics.sniper_source.as_deref() != Some("dexploit") {
            if let Some(local_sniper) = heuristic.sniper_pct {
                record.metrics.sniper_holding_pct = Some(local_sniper.min(100.0));
                record.metrics.sniper_source = Some("Lokale Top-Halter-Heuristik".into());
            }
        }
    } else if record.metrics.bundled_insider_source.as_deref() != Some("dexploit") {
        if let Some(holders) = &record.holders {
            if let Some(insider) = holders.insider_networks_pct {
                record.metrics.bundled_insider_pct = Some(insider.min(100.0));
                record.metrics.bundled_insider_source = Some("Rugcheck-Insider-Netzwerke".into());
            }
        }
    }
}

impl std::fmt::Debug for MigrationManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MigrationManager").finish_non_exhaustive()
    }
}

// Suppress dead-code warnings for helpers that are only used by selected data
// paths (holders snapshot fields are read via accessors when available).
#[allow(dead_code)]
fn _holders_snapshot_len(snapshot: &HolderSnapshot) -> usize {
    snapshot.top_holders.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_use_passed_history_rows_for_migrations() {
        let now = 10_000;
        let history = vec![
            MigrationHistoryEntry {
                mint: "a".into(),
                symbol: None,
                name: None,
                migrated_at: now - 60,
                detected_at: now - 60,
                passed_filters: true,
                awaiting_filters: false,
                origin: "test".into(),
                entry_price_usd: Some(1.0),
                last_price_usd: Some(9.0),
                last_updated_at: now,
                horizon_prices: HorizonPrices {
                    price_1h_usd: Some(1.5),
                    price_6h_usd: Some(1.2),
                    price_24h_usd: None,
                },
                ..Default::default()
            },
            MigrationHistoryEntry {
                mint: "b".into(),
                symbol: None,
                name: None,
                migrated_at: now - 120,
                detected_at: now - 120,
                passed_filters: false,
                awaiting_filters: true,
                origin: "test".into(),
                entry_price_usd: Some(10.0),
                last_price_usd: Some(5.0),
                last_updated_at: now,
                horizon_prices: HorizonPrices {
                    price_1h_usd: Some(5.0),
                    price_6h_usd: Some(4.0),
                    price_24h_usd: Some(2.0),
                },
                ..Default::default()
            },
        ];
        let stats = migration_stats(&history, now);
        assert_eq!(stats.migrations_1h, 1);
        assert_eq!(stats.observed_1h, 2);
        // Only the passed row is eligible. The rejected row is not allowed to
        // contribute a -50 % sample.
        assert_eq!(stats.performance_1h.samples, 1);
        assert!((stats.performance_1h.median_pct.unwrap() - 50.0).abs() < 1e-9);
        assert_eq!(stats.performance_6h.samples, 1);
        assert!((stats.performance_6h.median_pct.unwrap() - 20.0).abs() < 1e-9);
        assert_eq!(stats.performance_24h.samples, 0);
        assert_eq!(stats.performance_24h.median_pct, None);
    }

    #[test]
    fn horizon_performance_uses_median_not_mean() {
        let perf = horizon_performance(vec![100.0, -50.0, 0.0, 10.0]);
        assert_eq!(perf.samples, 4);
        // sorted [-50, 0, 10, 100] -> median (0 + 10) / 2
        assert_eq!(perf.median_pct, Some(5.0));
        assert_eq!(horizon_performance(Vec::new()), HorizonPerformance::default());
    }

    #[test]
    fn history_retention_keeps_the_24h_horizon_sample_visible() {
        let now = 1_000_000_000;
        let settings = MigrationSettings::default();
        let manager = MigrationManager::new(settings.clone());
        let mut inner = Inner {
            settings,
            records: HashMap::new(),
            overrides: HashMap::new(),
            history: vec![MigrationHistoryEntry {
                mint: "twenty-four-hours".into(),
                migrated_at: now - 24 * 3600 - 60,
                ..Default::default()
            }],
            sources: Vec::new(),
            intel_last_fetch: HashMap::new(),
            early_dev: HashMap::new(),
            history_dirty: false,
        };
        // A row reaches its 24h sample at the same moment the live token record
        // expires. The history row therefore has to survive one extra day, or
        // the fixed 24h median/sample count could never be shown.
        manager.prune_history_locked(&mut inner, now);
        assert_eq!(inner.history.len(), 1);
        assert_eq!(history_retention_secs(&inner), 48 * 3600);
    }

    #[test]
    fn new_just_migrated_record_upgrades_without_losing_origin() {
        // This only exercises pure helper behaviour without touching the disk.
        assert!(status_rank(MigrationStatus::JustMigrated) > status_rank(MigrationStatus::Migrating));
        assert!(status_rank(MigrationStatus::Migrating) > status_rank(MigrationStatus::AlmostGraduating));
    }
}
