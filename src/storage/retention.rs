// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! The storage retention task: deletes events and stale backup or rotated-log
//! files older than `storage_retention.retention_hours`, then releases the disk
//! space the deletions freed.
//!
//! Events are deleted in small batches with a short pause between them, so no
//! single statement holds the write lock long enough to fail a concurrent
//! writer or a status read. The freed SQLite pages are handed back to the file
//! system through the store's own connection.
//!
//! The task never touches the active `config.toml`, wallet and key material,
//! the copy-task store, or the position and ledger bookkeeping. Config backups
//! are protected too: every one of them carries the encrypted wallet key and
//! the API credentials.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use crate::events;
use crate::logger::{self, LogTag};
use crate::paths;
use crate::process::shutdown::is_shutdown_requested;

use super::families::classify;
use super::types::Classification;

/// Delay before the first pass, so startup finishes opening its stores first.
const FIRST_PASS_DELAY: Duration = Duration::from_secs(60);
/// Rows deleted per statement; keeps one write transaction short.
const EVENT_BATCH_ROWS: usize = 5_000;
/// Pause between event batches so writers and dashboard reads get the lock.
const EVENT_BATCH_PAUSE: Duration = Duration::from_millis(50);

/// Name fragments that mark a file as a stale backup or a rotated log.
const STALE_NAME_FRAGMENTS: [&str; 3] = [".bak", ".old", ".log."];

/// Name fragments that mark credentials, bookkeeping and configuration files.
///
/// A name carrying one of these is never deleted, whatever its age: losing an
/// encrypted key, a config backup or a ledger row is not recoverable.
const PROTECTED_NAME_FRAGMENTS: &[&str] = &[
    "config.toml",
    "wallet",
    "keystore",
    "keypair",
    "vault",
    "secret",
    "seed",
    "mnemonic",
    "copy_trading",
    "position",
    "ledger",
];

static STARTED: AtomicBool = AtomicBool::new(false);

/// What one retention pass read from the configuration.
#[derive(Debug, Clone, Copy)]
struct Settings {
    enabled: bool,
    retention_hours: u64,
    /// The same span as `retention_hours`, for file ages.
    retention: Duration,
    interval: Duration,
}

impl Settings {
    fn from_config() -> Self {
        crate::config::with_config(|config| {
            let hours = config.storage_retention.retention_hours.max(1);
            let minutes = config.storage_retention.cleanup_interval_minutes.max(1);
            Settings {
                enabled: config.storage_retention.enabled,
                retention_hours: hours,
                retention: Duration::from_secs(hours.saturating_mul(60 * 60)),
                interval: Duration::from_secs(minutes.saturating_mul(60)),
            }
        })
    }
}

/// Start the retention task once per process. The first pass runs after a short
/// delay; later passes run every `storage_retention.cleanup_interval_minutes`,
/// and each pass re-reads the setting, so switching it off takes effect on the
/// next tick.
pub fn start_retention_task() {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    tokio::spawn(run_retention());
}

async fn run_retention() {
    logger::info(
        LogTag::System,
        &format!(
            "Storage retention scheduled: first pass in {}s, then every storage_retention.cleanup_interval_minutes",
            FIRST_PASS_DELAY.as_secs()
        ),
    );
    tokio::time::sleep(FIRST_PASS_DELAY).await;

    loop {
        if is_shutdown_requested() {
            return;
        }
        let settings = Settings::from_config();
        if settings.enabled {
            if let Err(error) = retention_pass(settings.retention_hours).await {
                logger::warning(
                    LogTag::System,
                    &format!("Storage retention pass failed: {error}"),
                );
            }
        }
        tokio::time::sleep(settings.interval).await;
    }
}

/// Delete expired events and stale files once, then log what was freed.
async fn retention_pass(retention_hours: u64) -> Result<(), crate::errors::StorageError> {
    let started = Instant::now();
    let events = purge_events(retention_hours).await?;

    let roots = [
        paths::get_data_directory(),
        paths::get_logs_directory(),
        paths::get_log_fallback_directory(),
    ];
    let retention = Duration::from_secs(retention_hours.max(1).saturating_mul(60 * 60));
    let files = tokio::task::spawn_blocking(move || {
        sweep_expired_files(&roots, SystemTime::now(), retention)
    })
    .await
    .map_err(|error| crate::errors::StorageError::Interrupted {
        operation: "sweep expired backup and log files".to_owned(),
        message: error.to_string(),
    })?;

    logger::info(
        LogTag::System,
        &format!(
            "Storage retention: deleted {} events ({} B reclaimed), {} files ({} B), {} failures, retention {} h, {} ms",
            events.events_deleted,
            events.bytes_reclaimed,
            files.deleted,
            files.bytes_freed,
            files.failures,
            retention_hours.max(1),
            started.elapsed().as_millis()
        ),
    );
    Ok(())
}

/// What deleting expired events did.
#[derive(Debug, Default)]
struct EventPurge {
    events_deleted: usize,
    bytes_reclaimed: u64,
}

/// Delete every event older than `retention_hours` in bounded batches, then
/// release the freed pages. A store that is switched off or not started yet is
/// left alone; the next pass tries again.
async fn purge_events(retention_hours: u64) -> Result<EventPurge, crate::errors::StorageError> {
    let db = match events::database() {
        Ok(db) => Arc::clone(db),
        Err(events::Error::Disabled | events::Error::NotInitialized) => {
            return Ok(EventPurge::default())
        }
        Err(error) => {
            return Err(crate::errors::StorageError::Interrupted {
                operation: "open the events store for retention".to_owned(),
                message: error.to_string(),
            })
        }
    };
    let hours = i64::try_from(retention_hours.max(1)).unwrap_or(i64::MAX);
    let cutoff = (chrono::Utc::now() - chrono::Duration::hours(hours)).to_rfc3339();

    let mut events_deleted = 0usize;
    loop {
        if is_shutdown_requested() {
            break;
        }
        let store = Arc::clone(&db);
        let cutoff = cutoff.clone();
        let batch = tokio::task::spawn_blocking(move || {
            store.delete_events_before(&cutoff, EVENT_BATCH_ROWS)
        })
        .await
        .map_err(|error| crate::errors::StorageError::Interrupted {
            operation: "delete expired events".to_owned(),
            message: error.to_string(),
        })?
        .map_err(|error| event_store_error("delete expired events", error))?;
        events_deleted += batch;
        if batch < EVENT_BATCH_ROWS {
            break;
        }
        tokio::time::sleep(EVENT_BATCH_PAUSE).await;
    }

    let bytes_reclaimed = if events_deleted > 0 {
        let store = Arc::clone(&db);
        tokio::task::spawn_blocking(move || store.reclaim_freed_space())
            .await
            .map_err(|error| crate::errors::StorageError::Interrupted {
                operation: "reclaim the space of deleted events".to_owned(),
                message: error.to_string(),
            })?
            .map_err(|error| event_store_error("reclaim the space of deleted events", error))?
    } else {
        0
    };

    Ok(EventPurge {
        events_deleted,
        bytes_reclaimed,
    })
}

/// Map an events failure onto the storage vocabulary; a database failure keeps
/// its class and names the store, everything else is reported as interrupted.
fn event_store_error(
    operation: &str,
    error: events::Error,
) -> crate::errors::StorageError {
    match error {
        events::Error::Database(source) => crate::errors::StorageError::Store {
            store: "events".to_owned(),
            source,
        },
        other => crate::errors::StorageError::Interrupted {
            operation: operation.to_owned(),
            message: other.to_string(),
        },
    }
}

/// What one file sweep did.
#[derive(Debug, Default)]
struct FileSweep {
    deleted: usize,
    bytes_freed: u64,
    failures: usize,
}

/// Delete expired backup and rotated-log files from the direct entries of
/// `roots`.
///
/// A candidate must be a plain file (never a directory or a symlink), carry a
/// stale name (`*.bak*`, `*.old`, `*.log.*`), be older than `retention`, carry
/// no protected name fragment, and be classified as `Unknown`: a declared file
/// family or a live store is never selected, whatever its name.
fn sweep_expired_files(roots: &[PathBuf], now: SystemTime, retention: Duration) -> FileSweep {
    let mut sweep = FileSweep::default();
    for root in roots {
        let entries = match fs::read_dir(root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                sweep.failures += 1;
                logger::warning(
                    LogTag::System,
                    &format!(
                        "Storage retention could not list {}: {error}",
                        root.display()
                    ),
                );
                continue;
            }
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                sweep.failures += 1;
                continue;
            };
            // `file_type` does not follow symlinks, so a link to a file outside
            // the root is not a plain file and is left alone.
            if !file_type.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_ascii_lowercase) else {
                continue;
            };
            if !is_stale_name(&name) || is_protected_name(&name) {
                continue;
            }
            if !matches!(classify(&path), Classification::Unknown) {
                continue;
            }
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(_) => {
                    sweep.failures += 1;
                    continue;
                }
            };
            let Ok(modified) = metadata.modified() else {
                sweep.failures += 1;
                continue;
            };
            // A timestamp in the future has no measurable age and is kept.
            let age = now.duration_since(modified).unwrap_or_default();
            if age < retention {
                continue;
            }
            match fs::remove_file(&path) {
                Ok(()) => {
                    sweep.deleted += 1;
                    sweep.bytes_freed = sweep.bytes_freed.saturating_add(metadata.len());
                    logger::info(
                        LogTag::System,
                        &format!(
                            "Storage retention deleted {} ({:.1} MB, {} h old)",
                            path.display(),
                            metadata.len() as f64 / (1024.0 * 1024.0),
                            age.as_secs() / 3600
                        ),
                    );
                }
                Err(error) => {
                    sweep.failures += 1;
                    logger::warning(
                        LogTag::System,
                        &format!(
                            "Storage retention could not delete {}: {error}",
                            path.display()
                        ),
                    );
                }
            }
        }
    }
    sweep
}

/// Whether a lowercased file name looks like a backup or a rotated log.
fn is_stale_name(name: &str) -> bool {
    STALE_NAME_FRAGMENTS
        .iter()
        .any(|fragment| name.contains(fragment))
}

/// Whether a lowercased file name belongs to credentials, bookkeeping or
/// configuration. `id.json` is the conventional Solana keypair file name.
fn is_protected_name(name: &str) -> bool {
    name == "id.json"
        || name.starts_with("id.json.")
        || PROTECTED_NAME_FRAGMENTS
            .iter()
            .any(|fragment| name.contains(fragment))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use std::path::Path;

    fn touch(path: &Path, age: Duration) {
        let mut file = File::create(path).expect("create file");
        file.write_all(b"stale\n").expect("write file");
        file.set_modified(SystemTime::now() - age)
            .expect("set modified time");
    }

    fn hours(value: u64) -> Duration {
        Duration::from_secs(value * 60 * 60)
    }

    /// Expired backups and rotated logs leave; young files, the active config,
    /// wallet and key material, the copy-task store and the bookkeeping stay.
    #[test]
    fn expired_backups_and_rotated_logs_are_deleted_and_protected_files_survive() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();
        let old = hours(25);
        let young = hours(1);

        let deleted = [
            "events.db.bak_20260101",
            "events.db-wal.bak_20260101",
            "screenerbot_20260101_1200.log.3",
            "cache.old",
        ];
        for name in deleted {
            touch(&root.join(name), old);
        }

        let protected = [
            "config.toml",
            "config.toml.bak-20260101",
            "wallet.json.bak",
            "keystore.json.old",
            "id.json.bak",
            "vault.db.bak",
            "copy_trading.db.bak",
            "positions.db.bak",
            "ledger.db.bak",
            "events.db",
            "latest.log",
        ];
        for name in protected {
            touch(&root.join(name), old);
        }

        let young_files = ["fresh.bak", "screenerbot_20261204_1200.log.2"];
        for name in young_files {
            touch(&root.join(name), young);
        }

        // A directory and its contents are never swept; the sweep is not
        // recursive and only removes plain files.
        let nested = root.join("nested");
        fs::create_dir(&nested).expect("create nested dir");
        touch(&nested.join("deep.bak"), old);

        let sweep = sweep_expired_files(
            std::slice::from_ref(&root.to_path_buf()),
            SystemTime::now(),
            hours(24),
        );

        assert_eq!(sweep.deleted, deleted.len(), "deleted {sweep:?}");
        assert!(sweep.bytes_freed > 0);
        assert_eq!(sweep.failures, 0);
        for name in deleted {
            assert!(!root.join(name).exists(), "{name} must be deleted");
        }
        for name in protected.iter().chain(young_files.iter()) {
            assert!(root.join(name).exists(), "{name} must survive");
        }
        assert!(nested.join("deep.bak").exists(), "nested files are out of scope");
    }
}
