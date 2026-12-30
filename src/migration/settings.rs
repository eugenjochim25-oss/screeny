// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Migration strategy settings.
//!
//! The migration screener intentionally keeps its configuration in its own
//! `migration.toml` file. This keeps the strategy easy to read and edit by hand
//! without coupling it to the (much larger) generic ScreenerBot filter schema.
//! Every threshold below maps directly to one check in `filters.rs`.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const SETTINGS_FILE: &str = "migration.toml";

/// Pump.fun bonding curves bond at 85 SOL. Kept in discovery settings because
/// it governs the on-chain phase calculation, not a threshold check.
pub const DEFAULT_GRADUATION_SOL: f64 = 85.0;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MigrationSettings {
    pub discovery: DiscoverySettings,
    pub thresholds: FilterThresholds,
    pub runtime: RuntimeSettings,
}

impl Default for MigrationSettings {
    fn default() -> Self {
        Self {
            discovery: DiscoverySettings::default(),
            thresholds: FilterThresholds::default(),
            runtime: RuntimeSettings::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscoverySettings {
    /// Keyless PumpPortal migration WebSocket stream. The only source that
    /// reliably reports "just migrated" tokens without an API key.
    pub pump_portal_enabled: bool,
    /// Optional Dexploit API key. When set, Dexploit supplies the near-graduation
    /// ("Almost graduating") stream and exact actor metrics (sniper / bundler /
    /// insider holdings, distinct holder count, dev holding).
    pub dexploit_api_key: String,
    /// On-chain sniper/bundle heuristic based on the first acquisition slot of
    /// Rugcheck's top holders. Used whenever Dexploit actor data is unavailable.
    pub enable_local_heuristics: bool,
    pub pumpfun_graduation_sol: f64,
    /// Top holder token accounts inspected by the local heuristic.
    pub heuristic_top_holders: usize,
}

impl Default for DiscoverySettings {
    fn default() -> Self {
        Self {
            pump_portal_enabled: true,
            dexploit_api_key: String::new(),
            enable_local_heuristics: true,
            pumpfun_graduation_sol: DEFAULT_GRADUATION_SOL,
            heuristic_top_holders: 10,
        }
    }
}

/// The "Pflicht-Filter" (mandatory) and "Qualitätsfilter" (quality) thresholds.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FilterThresholds {
    // --- Mandatory filters ------------------------------------------------
    pub curve_progress_min_pct: f64,
    pub dev_holding_max_pct: f64,
    pub top10_holders_max_pct: f64,
    pub top1_holder_max_pct: f64,
    pub bundled_insider_max_pct: f64,
    pub sniper_holding_max_pct: f64,
    pub unique_holders_min: u32,
    pub min_liquidity_sol: f64,
    pub token_age_max_hours: f64,
    /// Rugcheck reports the locked share of LP. A pool with 95%+ locked is
    /// treated as locked; PumpSwap launches normally report 100%.
    pub lp_lock_min_pct: f64,

    // --- Quality filters --------------------------------------------------
    /// Number of X (Twitter) links a token must have. Telegram, Discord,
    /// websites and other links do not count. Missing metrics are reported as
    /// `pending`, never as failures.
    pub min_socials: u32,
    pub instant_graduation_min_secs: i64,
    pub dev_sell_window_minutes: i64,
    pub dev_sell_max_drop_pct: f64,
}

impl Default for FilterThresholds {
    fn default() -> Self {
        Self {
            curve_progress_min_pct: 85.0,
            dev_holding_max_pct: 3.0,
            top10_holders_max_pct: 28.0,
            top1_holder_max_pct: 10.0,
            bundled_insider_max_pct: 15.0,
            sniper_holding_max_pct: 15.0,
            unique_holders_min: 80,
            min_liquidity_sol: 45.0,
            token_age_max_hours: 8.0,
            lp_lock_min_pct: 95.0,
            min_socials: 1,
            instant_graduation_min_secs: 60,
            dev_sell_window_minutes: 15,
            dev_sell_max_drop_pct: 2.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeSettings {
    pub refresh_interval_secs: u64,
    pub enrichment_interval_secs: i64,
    pub just_migrated_window_minutes: i64,
    /// Migrated tokens remain in memory for this long so the dashboard can keep
    /// updating their post-migration price/performance.
    pub retention_hours: i64,
    pub max_enrich_per_cycle: usize,
    /// Number of tokens enriched concurrently.

    pub enrich_concurrency: usize,
    pub request_timeout_secs: u64,
    pub intel_refresh_secs: i64,
    pub heuristic_refresh_secs: i64,
    pub override_ttl_minutes: i64,
    pub dev_history_retention_minutes: i64,
    pub max_tracked_tokens: usize,
}

impl Default for RuntimeSettings {
    fn default() -> Self {
        Self {
            refresh_interval_secs: 10,
            enrichment_interval_secs: 45,
            just_migrated_window_minutes: 60,
            retention_hours: 24,
            // The Dexploit seed returns up to 100 tokens at once. A larger
            // per-cycle batch keeps the first-pass backlog under roughly one
            // minute instead of four. Concurrency is capped separately so we
            // do not burst every provider at once.
            max_enrich_per_cycle: 16,
            enrich_concurrency: 4,
            request_timeout_secs: 12,
            intel_refresh_secs: 120,
            heuristic_refresh_secs: 900,
            override_ttl_minutes: 30,
            dev_history_retention_minutes: 60,
            max_tracked_tokens: 500,
        }
    }
}

/// Partial threshold update. Used both by the global "Quick adjust" form and by
/// the per-token temporary override. `None` fields keep the current value.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FilterOverrides {
    pub curve_progress_min_pct: Option<f64>,
    pub dev_holding_max_pct: Option<f64>,
    pub top10_holders_max_pct: Option<f64>,
    pub top1_holder_max_pct: Option<f64>,
    pub bundled_insider_max_pct: Option<f64>,
    pub sniper_holding_max_pct: Option<f64>,
    pub unique_holders_min: Option<u32>,
    pub min_liquidity_sol: Option<f64>,
    pub token_age_max_hours: Option<f64>,
    pub lp_lock_min_pct: Option<f64>,
    pub dev_sell_max_drop_pct: Option<f64>,
}

impl FilterOverrides {
    pub fn is_empty(&self) -> bool {
        self.curve_progress_min_pct.is_none()
            && self.dev_holding_max_pct.is_none()
            && self.top10_holders_max_pct.is_none()
            && self.top1_holder_max_pct.is_none()
            && self.bundled_insider_max_pct.is_none()
            && self.sniper_holding_max_pct.is_none()
            && self.unique_holders_min.is_none()
            && self.min_liquidity_sol.is_none()
            && self.token_age_max_hours.is_none()
            && self.lp_lock_min_pct.is_none()
            && self.dev_sell_max_drop_pct.is_none()
    }

    /// Reject obviously nonsensical thresholds before they are persisted.
    pub fn validate(&self) -> Result<(), String> {
        fn pct(name: &str, value: Option<f64>) -> Result<(), String> {
            match value {
                Some(v) if !(0.0..=100.0).contains(&v) => {
                    Err(format!("{name} muss zwischen 0 und 100 liegen"))
                }
                Some(v) if !v.is_finite() => Err(format!("{name} muss eine endliche Zahl sein")),
                _ => Ok(()),
            }
        }
        fn non_negative(name: &str, value: Option<f64>) -> Result<(), String> {
            match value {
                Some(v) if !v.is_finite() || v < 0.0 => {
                    Err(format!("{name} muss eine nichtnegative Zahl sein"))
                }
                _ => Ok(()),
            }
        }
        pct("curve_progress_min_pct", self.curve_progress_min_pct)?;
        pct("dev_holding_max_pct", self.dev_holding_max_pct)?;
        pct("top10_holders_max_pct", self.top10_holders_max_pct)?;
        pct("top1_holder_max_pct", self.top1_holder_max_pct)?;
        pct("bundled_insider_max_pct", self.bundled_insider_max_pct)?;
        pct("sniper_holding_max_pct", self.sniper_holding_max_pct)?;
        pct("lp_lock_min_pct", self.lp_lock_min_pct)?;
        non_negative("min_liquidity_sol", self.min_liquidity_sol)?;
        non_negative("dev_sell_max_drop_pct", self.dev_sell_max_drop_pct)?;
        match self.token_age_max_hours {
            Some(v) if !v.is_finite() || v <= 0.0 => {
                Err("token_age_max_hours muss größer als 0 sein".into())
            }
            _ => Ok(()),
        }
    }

    pub fn apply_to(&self, base: &FilterThresholds) -> FilterThresholds {
        let mut next = base.clone();
        if let Some(v) = self.curve_progress_min_pct {
            next.curve_progress_min_pct = v;
        }
        if let Some(v) = self.dev_holding_max_pct {
            next.dev_holding_max_pct = v;
        }
        if let Some(v) = self.top10_holders_max_pct {
            next.top10_holders_max_pct = v;
        }
        if let Some(v) = self.top1_holder_max_pct {
            next.top1_holder_max_pct = v;
        }
        if let Some(v) = self.bundled_insider_max_pct {
            next.bundled_insider_max_pct = v;
        }
        if let Some(v) = self.sniper_holding_max_pct {
            next.sniper_holding_max_pct = v;
        }
        if let Some(v) = self.unique_holders_min {
            next.unique_holders_min = v;
        }
        if let Some(v) = self.min_liquidity_sol {
            next.min_liquidity_sol = v;
        }
        if let Some(v) = self.token_age_max_hours {
            next.token_age_max_hours = v;
        }
        if let Some(v) = self.lp_lock_min_pct {
            next.lp_lock_min_pct = v;
        }
        if let Some(v) = self.dev_sell_max_drop_pct {
            next.dev_sell_max_drop_pct = v;
        }
        next
    }
}

impl MigrationSettings {
    pub fn validate(&self) -> Result<(), String> {
        let overrides = FilterOverrides {
            curve_progress_min_pct: Some(self.thresholds.curve_progress_min_pct),
            dev_holding_max_pct: Some(self.thresholds.dev_holding_max_pct),
            top10_holders_max_pct: Some(self.thresholds.top10_holders_max_pct),
            top1_holder_max_pct: Some(self.thresholds.top1_holder_max_pct),
            bundled_insider_max_pct: Some(self.thresholds.bundled_insider_max_pct),
            sniper_holding_max_pct: Some(self.thresholds.sniper_holding_max_pct),
            unique_holders_min: Some(self.thresholds.unique_holders_min),
            min_liquidity_sol: Some(self.thresholds.min_liquidity_sol),
            token_age_max_hours: Some(self.thresholds.token_age_max_hours),
            lp_lock_min_pct: Some(self.thresholds.lp_lock_min_pct),
            dev_sell_max_drop_pct: Some(self.thresholds.dev_sell_max_drop_pct),
        };
        overrides.validate()?;
        if self.thresholds.instant_graduation_min_secs < 0 {
            return Err("instant_graduation_min_secs darf nicht negativ sein".into());
        }
        if self.thresholds.dev_sell_window_minutes <= 0 {
            return Err("dev_sell_window_minutes muss größer als 0 sein".into());
        }
        if self.thresholds.unique_holders_min == 0 {
            return Err("unique_holders_min muss größer als 0 sein".into());
        }
        if self.discovery.pumpfun_graduation_sol <= 0.0 || !self.discovery.pumpfun_graduation_sol.is_finite() {
            return Err("pumpfun_graduation_sol muss größer als 0 sein".into());
        }
        Ok(())
    }
}

pub fn settings_path() -> PathBuf {
    crate::paths::get_data_directory().join(SETTINGS_FILE)
}

/// Load settings from `migration.toml`. A missing file yields defaults and is
/// written on first load so users immediately see the available knobs. A file
/// that fails to parse is not overwritten: the error is logged and defaults are
/// used for this run, leaving the user's file intact.
pub fn load() -> MigrationSettings {
    let path = settings_path();
    load_from(&path)
}

pub fn load_from(path: &std::path::Path) -> MigrationSettings {
    match std::fs::read_to_string(path) {
        Ok(raw) => match toml::from_str::<MigrationSettings>(&raw) {
            Ok(settings) => {
                if let Err(error) = settings.validate() {
                    crate::logger::warning(
                        crate::logger::LogTag::Other("migration".into()),
                        &format!("migration.toml has invalid thresholds ({error}); using defaults"),
                    );
                    MigrationSettings::default()
                } else {
                    settings
                }
            }
            Err(error) => {
                crate::logger::warning(
                    crate::logger::LogTag::Other("migration".into()),
                    &format!("could not parse {}: {error}; using defaults", path.display()),
                );
                MigrationSettings::default()
            }
        },
        Err(_) => {
            let defaults = MigrationSettings::default();
            if let Err(error) = save_to(&defaults, path) {
                crate::logger::warning(
                    crate::logger::LogTag::Other("migration".into()),
                    &format!("could not write default migration.toml: {error}"),
                );
            }
            defaults
        }
    }
}

pub fn save(settings: &MigrationSettings) -> Result<(), String> {
    save_to(settings, &settings_path())
}

fn save_to(settings: &MigrationSettings, path: &std::path::Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let body = toml::to_string_pretty(settings).map_err(|e| e.to_string())?;
    std::fs::write(path, body).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_required_strategy() {
        let t = FilterThresholds::default();
        assert_eq!(t.curve_progress_min_pct, 85.0);
        assert_eq!(t.dev_holding_max_pct, 3.0);
        assert_eq!(t.top10_holders_max_pct, 28.0);
        assert_eq!(t.top1_holder_max_pct, 10.0);
        assert_eq!(t.bundled_insider_max_pct, 15.0);
        assert_eq!(t.sniper_holding_max_pct, 15.0);
        assert_eq!(t.unique_holders_min, 80);
        assert_eq!(t.min_liquidity_sol, 45.0);
        assert_eq!(t.token_age_max_hours, 8.0);
        assert_eq!(t.min_socials, 1);
        assert_eq!(t.instant_graduation_min_secs, 60);
        assert_eq!(t.dev_sell_window_minutes, 15);
    }

    #[test]
    fn overrides_only_change_the_named_fields() {
        let base = FilterThresholds::default();
        let adjusted = FilterOverrides {
            dev_holding_max_pct: Some(5.0),
            min_liquidity_sol: Some(30.0),
            ..Default::default()
        }
        .apply_to(&base);
        assert_eq!(adjusted.dev_holding_max_pct, 5.0);
        assert_eq!(adjusted.min_liquidity_sol, 30.0);
        assert_eq!(adjusted.top10_holders_max_pct, 28.0);
    }

    #[test]
    fn validation_rejects_impossible_percentages() {
        let bad = FilterOverrides {
            top10_holders_max_pct: Some(101.0),
            ..Default::default()
        };
        assert!(bad.validate().is_err());
    }
}
