// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Storage retention configuration: the background cleanup that deletes expired
//! events and stale backup or rotated-log files and releases their disk space.

use crate::config::metadata::{ConfigCategory, ConfigImpact};
use crate::field_metadata;

// ============================================================================
// STORAGE RETENTION CONFIGURATION
// ============================================================================

config_struct! {
    /// Storage retention configuration.
    ///
    /// The retention task deletes events older than `retention_hours` in small
    /// batches and removes `*.bak*`, `*.old` and rotated `*.log.*` files older
    /// than the same span from the data and log directories, then hands the
    /// freed SQLite pages back to the file system.
    ///
    /// Never deleted: the active `config.toml`, wallet and key files, the copy
    /// task store, and the position and ledger bookkeeping.
    pub struct StorageRetentionConfig {
        /// Run the retention task.
        #[metadata(field_metadata! {
            impact: ConfigImpact::Medium,
            category: ConfigCategory::Retention,
        })]
        enabled: bool = true,

        /// Age in hours after which events and stale backup or log files are
        /// deleted.
        #[metadata(field_metadata! {
            impact: ConfigImpact::Medium,
            category: ConfigCategory::Retention,
            min: 1.0,
            step: 1.0,
        })]
        retention_hours: u64 = 24,

        /// How often the retention task runs.
        #[metadata(field_metadata! {
            impact: ConfigImpact::Low,
            category: ConfigCategory::Retention,
            min: 1.0,
            step: 1.0,
        })]
        cleanup_interval_minutes: u64 = 60,
    }
}
