// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Snapshot collectors — gathers system state snapshots for SSE broadcast.

use chrono::Utc;
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::RwLock;
use std::time::Duration;
use sysinfo::System;
use tokio::task::spawn_blocking;

use super::types::*;
use super::{MAX_PENDING_QUEUE_SAMPLE, MAX_WALLET_TOKENS, SYSTEM_METRICS_CACHE_SECS};
use crate::{
    config,
    global::{
        are_core_services_ready, get_pending_services, POOL_SERVICE_READY, POSITIONS_SYSTEM_READY,
        TOKENS_SYSTEM_READY, TRANSACTIONS_SYSTEM_READY,
    },
    logger::{self, LogTag},
    wallet::{get_current_wallet_status, get_snapshot_token_balances},
};

pub fn collect_service_status_snapshot() -> ServiceStatusSnapshot {
    let now = Utc::now();
    let all_ready = are_core_services_ready();
    let pending = get_pending_services();
    let pending_message = if pending.is_empty() {
        None
    } else {
        Some(format!("Waiting for: {}", pending.join(", ")))
    };

    let tokens_ready = TOKENS_SYSTEM_READY.load(Ordering::SeqCst);
    let positions_ready = POSITIONS_SYSTEM_READY.load(Ordering::SeqCst);
    let pool_ready = POOL_SERVICE_READY.load(Ordering::SeqCst);
    let transactions_ready = TRANSACTIONS_SYSTEM_READY.load(Ordering::SeqCst);

    ServiceStatusSnapshot {
        tokens_system: ServiceStateSnapshot::new(tokens_ready, now, pending_message.clone()),
        positions_system: ServiceStateSnapshot::new(positions_ready, now, pending_message.clone()),
        pool_service: ServiceStateSnapshot::new(pool_ready, now, pending_message.clone()),
        transactions_system: ServiceStateSnapshot::new(transactions_ready, now, pending_message),
        all_ready,
    }
}

/// Get cached system metrics for dashboard endpoints
/// Uses the same 5-second cache as collect_system_metrics_snapshot
pub async fn get_cached_system_metrics() -> SystemMetricsSnapshot {
    collect_system_metrics_snapshot(None).await
}

/// The system metrics of the last answer. Reading them with sysinfo takes long
/// enough to be seen in a response time, so they are refreshed off the request
/// path.
static SYSTEM_METRICS: CountedFigures<SystemMetricsSnapshot> =
    CountedFigures::new(Duration::from_secs(SYSTEM_METRICS_CACHE_SECS));

pub(super) async fn collect_system_metrics_snapshot(
    rpc_metrics: Option<RpcMetricsSummary>,
) -> SystemMetricsSnapshot {
    system_metrics_with(rpc_metrics, &SYSTEM_METRICS, count_system_metrics).await
}

/// The system metrics for an answer from `figures`, with `count` reading them
/// when they must be (re)counted, and the RPC figures of `rpc_metrics` applied.
async fn system_metrics_with<F, Fut>(
    rpc_metrics: Option<RpcMetricsSummary>,
    figures: &'static CountedFigures<SystemMetricsSnapshot>,
    count: F,
) -> SystemMetricsSnapshot
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = Option<SystemMetricsSnapshot>> + Send + 'static,
{
    let mut metrics = figures.get(count).await.unwrap_or_default();
    if let Some(rpc) = rpc_metrics {
        metrics.rpc_calls_total = rpc.total_calls;
        metrics.rpc_calls_failed = rpc.total_errors;
        metrics.rpc_success_rate = rpc.success_rate;
        metrics.rpc_calls_per_minute_recent = rpc.recent_calls_per_minute;
    }

    metrics
}

/// Read the CPU and memory use of the system and of this process.
async fn count_system_metrics() -> Option<SystemMetricsSnapshot> {
    spawn_blocking(move || {
        let mut sys = System::new_all();
        sys.refresh_all();

        let cpu_system_percent = sys.global_cpu_usage();
        // sysinfo returns memory in bytes, convert to MB (bytes / 1024 / 1024)
        let system_memory_total_mb = (sys.total_memory() / 1024 / 1024) as u64;
        let system_memory_used_mb = (sys.used_memory() / 1024 / 1024) as u64;

        let (process_memory_mb, cpu_process_percent) = match sysinfo::get_current_pid() {
            Ok(pid) => match sys.process(pid) {
                // process.memory() returns bytes, convert to MB
                Some(process) => ((process.memory() / 1024 / 1024) as u64, process.cpu_usage()),
                None => (0, 0.0),
            },
            Err(_) => (0, 0.0),
        };

        let thread_count = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);

        SystemMetricsSnapshot {
            memory_usage_mb: system_memory_used_mb,
            cpu_usage_percent: cpu_system_percent,
            system_memory_used_mb,
            system_memory_total_mb,
            process_memory_mb,
            cpu_system_percent,
            cpu_process_percent,
            active_threads: thread_count,
            rpc_calls_total: 0,
            rpc_calls_failed: 0,
            rpc_success_rate: 100.0,
            rpc_calls_per_minute_recent: 0.0,
        }
    })
    .await
    .ok()
}

pub(super) async fn collect_wallet_snapshot() -> Option<WalletStatusSnapshot> {
    if crate::global::is_explore_mode() {
        return None;
    }

    // The wallet-monitor database opens synchronously in `WalletService::initialize`,
    // but the webserver is up (and pollable) long before that — during the
    // no-config and full-mode-starting windows. "No snapshot yet" there is the
    // expected pre-initialization state, not a failure, so stay quiet instead of
    // warning; a query failure AFTER readiness still warns below.
    if !crate::wallet::is_wallet_database_ready() {
        return None;
    }

    match get_current_wallet_status().await {
        Ok(Some(snapshot)) => {
            let mut token_balances = Vec::new();

            if let Some(id) = snapshot.id {
                match get_snapshot_token_balances(id).await {
                    Ok(tokens) => {
                        let converted: crate::wallets::Result<Vec<_>> = tokens
                            .into_iter()
                            .take(MAX_WALLET_TOKENS)
                            .map(|token| {
                                Ok(WalletTokenBalanceSnapshot {
                                    balance: crate::wallets::balance_for_numeric_wire(
                                        &token.mint,
                                        token.balance,
                                    )?,
                                    mint: token.mint,
                                    balance_ui: token.balance_ui,
                                    decimals: token.decimals,
                                    is_token_2022: token.is_token_2022,
                                })
                            })
                            .collect();
                        match converted {
                            Ok(rows) => token_balances = rows,
                            Err(err) => {
                                logger::warning(
                                    LogTag::Webserver,
                                    &format!("Failed to project wallet token balances: {err}"),
                                );
                                return None;
                            }
                        }
                    }
                    Err(err) => {
                        logger::warning(
                            LogTag::Webserver,
                            &format!("Failed to load wallet token balances: {err}"),
                        );
                        return None;
                    }
                }
            }

            Some(WalletStatusSnapshot {
                sol_balance: snapshot.native_balance,
                native_balance_raw: snapshot.native_balance_raw,
                usdc_balance: 0.0,
                total_tokens_count: snapshot.total_tokens_count,
                snapshot_time: Some(snapshot.snapshot_time),
                token_balances,
            })
        }
        Ok(None) => None,
        Err(err) => {
            logger::warning(
                LogTag::Webserver,
                &format!("Failed to load current wallet snapshot: {err}"),
            );
            None
        }
    }
}

pub(super) async fn collect_ohlcv_stats_snapshot() -> Option<OhlcvStatsSnapshot> {
    crate::ohlcvs::get_monitor_stats(crate::chains::ChainScope::All)
        .await
        .map(|stats| {
            let telemetry = stats.telemetry.clone();
            let telemetry_snapshot = OhlcvTelemetrySnapshot {
                monitor_cycle_started_at: telemetry.monitor_cycle_started_at,
                monitor_cycle_completed_at: telemetry.monitor_cycle_completed_at,
                monitor_cycle_duration_ms: telemetry.monitor_cycle_duration_ms,
                monitor_cycle_tokens_processed: telemetry.monitor_cycle_tokens_processed,
                monitor_cycle_total: telemetry.monitor_cycle_total,
                gap_cycle_started_at: telemetry.gap_cycle_started_at,
                gap_cycle_completed_at: telemetry.gap_cycle_completed_at,
                gap_cycle_duration_ms: telemetry.gap_cycle_duration_ms,
                gap_cycle_tokens_processed: telemetry.gap_cycle_tokens_processed,
                gap_cycle_total: telemetry.gap_cycle_total,
                last_rate_limit_at: telemetry.last_rate_limit_at,
                rate_limit_events: telemetry.rate_limit_events,
                total_backfills_scheduled: telemetry.total_backfills_scheduled,
                total_backfills_completed: telemetry.total_backfills_completed,
                total_backfills_failed: telemetry.total_backfills_failed,
                last_backfill_started_at: telemetry.last_backfill_started_at,
                last_backfill_completed_at: telemetry.last_backfill_completed_at,
                last_backfill_duration_ms: telemetry.last_backfill_duration_ms,
                last_backfill_points: telemetry.last_backfill_points,
                last_backfill_error: telemetry.last_backfill_error.clone(),
            };

            let top_open_gaps = stats
                .top_open_gaps
                .iter()
                .map(|gap| OhlcvGapSummarySnapshot {
                    chain: gap.chain,
                    mint: gap.mint.clone(),
                    open_gaps: gap.open_gaps,
                    largest_gap_seconds: gap.largest_gap_seconds,
                    latest_gap_end: gap.latest_gap_end,
                })
                .collect::<Vec<_>>();

            OhlcvStatsSnapshot {
                total_tokens: stats.total_tokens,
                critical_tokens: stats.critical_tokens,
                high_tokens: stats.high_tokens,
                medium_tokens: stats.medium_tokens,
                low_tokens: stats.low_tokens,
                cache_hit_rate: (stats.cache_hit_rate * 100.0).clamp(0.0, 100.0),
                api_calls_per_minute: stats.api_calls_per_minute,
                telemetry: telemetry_snapshot,
                backfills_in_progress: stats.backfills_in_progress,
                open_gap_tokens: stats.open_gap_tokens,
                open_gap_total: stats.open_gap_total,
                top_open_gaps,
            }
        })
}

pub(super) fn collect_pool_service_snapshot() -> Option<PoolServiceStatusSnapshot> {
    let running = crate::pools::is_pool_service_running();
    let system_ready = POOL_SERVICE_READY.load(Ordering::SeqCst);

    let cache_stats = crate::pools::get_cache_stats(crate::chains::ChainScope::All);
    let monitored_tokens_count: usize = crate::chains::ChainScope::All
        .chains()
        .into_iter()
        .map(|chain| crate::pools::get_available_tokens(chain).len())
        .sum();
    let price_subscribers = 0;

    let pricing = crate::pools::pricing_status(crate::chains::ChainScope::All);

    let analyzer_snapshot = pricing.directory.map(|directory| PoolAnalyzerSnapshot {
        total_pools: directory.total_pools,
        program_distribution: directory
            .pools_by_protocol
            .into_iter()
            .map(|(program, count)| PoolProgramCount { program, count })
            .collect(),
    });

    let fetcher_snapshot = pricing.fetch.map(|fetch| PoolFetcherSnapshot {
        total_bundles: fetch.total_bundles,
        bundles_with_data: fetch.bundles_with_data,
        total_accounts_tracked: fetch.total_accounts_tracked,
    });

    Some(PoolServiceStatusSnapshot {
        running,
        system_ready,
        monitored_tokens: monitored_tokens_count,
        monitored_capacity: crate::pools::types::max_watched_tokens(),
        price_subscribers,
        cache: PoolCacheSnapshot {
            total_prices: cache_stats.total_prices,
            fresh_prices: cache_stats.fresh_prices,
            history_entries: cache_stats.history_entries,
        },
        analyzer: analyzer_snapshot,
        fetcher: fetcher_snapshot,
    })
}

pub(super) async fn collect_token_discovery_snapshot() -> Option<TokenDiscoveryStatusSnapshot> {
    // Token discovery service stats are not available; the section stays hidden.
    None
}

pub(super) async fn collect_dexscreener_status_snapshot() -> Option<DexscreenerStatusSnapshot> {
    // Placeholder snapshot shows disabled/zeroed metrics
    return Some(DexscreenerStatusSnapshot {
        enabled: config::with_config(|cfg| cfg.tokens.sources.dexscreener.enabled),
        initialized: false,
        rate_limit_per_minute: 0,
        discovery_rate_limit_per_minute: 0,
        max_tokens_per_call: 0,
        token_cache_entries: 0,
        token_cache_fresh: 0,
        pool_cache_entries: 0,
        pool_cache_fresh: 0,
        price_cache_ttl_secs: 0,
        pool_cache_ttl_secs: 0,
        api_total_requests: 0,
        api_successful_requests: 0,
        api_failed_requests: 0,
        api_success_rate: 0.0,
        api_cache_hits: 0,
        api_cache_misses: 0,
        api_cache_hit_rate: 0.0,
        api_average_response_ms: 0.0,
        last_request_time: None,
    });
}

pub(super) async fn collect_gecko_terminal_status_snapshot() -> Option<GeckoTerminalStatusSnapshot>
{
    // TODO: Rewire to new API stats trackers under tokens::api
    let enabled = config::with_config(|cfg| cfg.tokens.sources.geckoterminal.enabled);
    Some(GeckoTerminalStatusSnapshot {
        enabled,
        initialized: false,
        rate_limit_per_minute: 0,
        max_tokens_per_batch: 0,
        cache_entries: 0,
        cache_fresh: 0,
        cache_ttl_secs: 0,
        api_total_requests: 0,
        api_successful_requests: 0,
        api_failed_requests: 0,
        api_success_rate: 0.0,
        api_cache_hits: 0,
        api_cache_misses: 0,
        api_cache_hit_rate: 0.0,
        api_average_response_ms: 0.0,
        last_request_time: None,
        last_success_time: None,
        last_error_time: None,
        last_error_message: None,
        current_rate_limit_calls: 0,
        current_rate_limit_max: 0,
        rate_limit_resets_in_ms: Some(0),
    })
}

/// How long the events figures of a status answer stay as they are. Counting
/// the events table takes longer the more rows it holds, so the figures are
/// recounted off the request path: once they are this old an answer hands out
/// the previous ones and starts one recount in the background.
const EVENTS_SNAPSHOT_TTL: Duration = Duration::from_secs(30);

/// The events figures of the last status answer, counted off the request path.
static EVENTS_FIGURES: CountedFigures<EventsStatusSnapshot> =
    CountedFigures::new(EVENTS_SNAPSHOT_TTL);

pub(super) async fn collect_events_snapshot() -> Option<EventsStatusSnapshot> {
    EVENTS_FIGURES.get(load_events_snapshot).await
}

/// Figures that take long to count, so an answer hands them out as they were
/// counted last. The first answer of the process waits for the first count.
/// Every later answer returns at once with the counted figures and, once they
/// are older than the time to live, starts one recount in the background — one
/// at a time — that replaces them when it has finished.
///
/// `count` answers `None` while there is nothing to count, such as a store that
/// is not open yet. Such an answer is not remembered, so the next one counts again.
struct CountedFigures<T> {
    time_to_live: Duration,
    counted: RwLock<Option<(tokio::time::Instant, T)>>,
    /// Set while a recount runs, so that stale answers start one and not one each.
    recounting: AtomicBool,
}

impl<T: Clone> CountedFigures<T> {
    const fn new(time_to_live: Duration) -> Self {
        Self {
            time_to_live,
            counted: RwLock::new(None),
            recounting: AtomicBool::new(false),
        }
    }

    /// The figures for an answer, with `count` counting them.
    async fn get<F, Fut>(&'static self, count: F) -> Option<T>
    where
        T: Send + Sync + 'static,
        F: Fn() -> Fut + Send + 'static,
        Fut: Future<Output = Option<T>> + Send + 'static,
    {
        let counted = self.counted.read().unwrap().clone();
        let Some((counted_at, figures)) = counted else {
            let figures = count().await;
            if let Some(fresh) = &figures {
                *self.counted.write().unwrap() = Some((tokio::time::Instant::now(), fresh.clone()));
            }
            return figures;
        };

        if counted_at.elapsed() >= self.time_to_live
            && !self.recounting.swap(true, Ordering::AcqRel)
        {
            tokio::spawn(async move {
                // However the recount ends, a later answer can start the next one.
                let _recount = EndRecount(self);
                if let Some(fresh) = count().await {
                    *self.counted.write().unwrap() = Some((tokio::time::Instant::now(), fresh));
                }
            });
        }

        Some(figures)
    }
}

/// Clears `recounting` when the recount that holds it ends.
struct EndRecount<T: 'static>(&'static CountedFigures<T>);

impl<T> Drop for EndRecount<T> {
    fn drop(&mut self) {
        self.0.recounting.store(false, Ordering::Release);
    }
}

/// Count the events figures: the store's totals, the last 24 hours by category
/// and the last ten events.
async fn load_events_snapshot() -> Option<EventsStatusSnapshot> {
    let db = crate::events::EVENTS_DB.get()?;

    // Get database stats
    let db_stats = match crate::events::on_blocking_pool(db, |store| store.get_stats()).await {
        Ok(stats) => stats,
        Err(e) => {
            logger::warning(
                LogTag::Webserver,
                &format!("Failed to load events database stats: {e}"),
            );
            HashMap::new()
        }
    };

    let total_events = db_stats.get("total_events").copied().unwrap_or_default();
    let events_24h = db_stats.get("events_24h").copied().unwrap_or_default();
    let db_size_bytes = db_stats.get("db_size_bytes").copied().unwrap_or_default();

    // Get category counts for last 24 hours
    let category_counts = match crate::events::count_by_category(24).await {
        Ok(counts) => counts,
        Err(e) => {
            logger::warning(
                LogTag::Webserver,
                &format!("Failed to load events category counts: {e}"),
            );
            HashMap::new()
        }
    };

    // Get recent events (last 10)
    let recent_events_raw = match crate::events::recent_all(10).await {
        Ok(events) => events,
        Err(e) => {
            logger::warning(
                LogTag::Webserver,
                &format!("Failed to load recent events: {e}"),
            );
            Vec::new()
        }
    };

    let recent_events = recent_events_raw
        .into_iter()
        .map(|event| EventSnapshot {
            id: event.id.unwrap_or_default(),
            event_time: event.event_time.to_rfc3339(),
            category: event.category.to_string(),
            subtype: event.subtype,
            severity: event.severity.to_string(),
            mint: event.mint,
            reference_id: event.reference_id,
        })
        .collect();

    Some(EventsStatusSnapshot {
        running: true,
        total_events,
        events_24h,
        db_size_bytes,
        category_counts,
        recent_events,
    })
}

pub(super) async fn collect_transactions_snapshot() -> Option<TransactionsStatusSnapshot> {
    let running = crate::transactions::is_global_transaction_service_running().await;
    let system_ready = TRANSACTIONS_SYSTEM_READY.load(Ordering::SeqCst);
    let global_pending = crate::transactions::utils::get_pending_transactions_count().await as u64;

    let mut stats = crate::transactions::TransactionStats::default();
    let mut wallet_pubkey: Option<String> = None;
    let mut last_signature_check: Option<String> = None;
    let mut pending_entries: Vec<(String, chrono::DateTime<Utc>)> = Vec::new();
    let mut deferred_retries: u64 = 0;
    let mut db_arc;

    if let Some(manager_arc) = crate::transactions::get_global_transaction_manager().await {
        let manager = manager_arc.lock().await;
        stats = manager.get_stats();
        wallet_pubkey = Some(manager.subject().address());
        last_signature_check = manager.last_signature_check.clone();
        deferred_retries = manager.get_deferred_retries_count() as u64;
        pending_entries = manager
            .pending_transactions
            .iter()
            .map(|(sig, ts)| (sig.clone(), *ts))
            .collect();
        db_arc = manager.get_transaction_database();
    } else {
        db_arc = crate::transactions::get_transaction_database().await;
    }

    let now = Utc::now();
    let mut queue_snapshot = TransactionQueueSnapshot {
        pending_local: pending_entries.len() as u64,
        pending_global: global_pending,
        deferred_retries,
        sample: Vec::new(),
        oldest_age_seconds: None,
    };

    if !pending_entries.is_empty() {
        pending_entries.sort_by_key(|(_, ts)| *ts);
        queue_snapshot.sample = pending_entries
            .iter()
            .take(MAX_PENDING_QUEUE_SAMPLE)
            .map(|(sig, ts)| TransactionPendingSnapshot {
                signature: sig.clone(),
                age_seconds: (now - *ts).num_seconds().max(0),
            })
            .collect();
        if let Some((_, ts)) = pending_entries.first() {
            queue_snapshot.oldest_age_seconds = Some((now - *ts).num_seconds().max(0));
        }
    }

    if db_arc.is_none() {
        db_arc = crate::transactions::get_transaction_database().await;
    }

    let mut database_snapshot = None;
    let mut bootstrap_snapshot = None;
    let mut newest_signature: Option<String> = None;
    let mut oldest_signature: Option<String> = None;

    if let Some(db) = db_arc {
        match db.get_stats().await {
            Ok(db_stats) => {
                stats.total_transactions = db_stats.total_raw_transactions;
                stats.known_signatures_count = db_stats.total_known_signatures;
                stats.pending_transactions_count = db_stats.total_pending_transactions;
                // Treat raw minus processed rows as "new" transactions still awaiting analysis.
                stats.new_transactions_count = db_stats
                    .total_raw_transactions
                    .saturating_sub(db_stats.total_processed_transactions);

                database_snapshot = Some(TransactionDatabaseSnapshot {
                    raw_transactions: db_stats.total_raw_transactions,
                    processed_transactions: db_stats.total_processed_transactions,
                    known_signatures: db_stats.total_known_signatures,
                    pending_records: db_stats.total_pending_transactions,
                    deferred_retry_records: db_stats.total_deferred_retries,
                    size_bytes: db_stats.database_size_bytes,
                    schema_version: db_stats.schema_version,
                    last_updated: db_stats.last_updated.to_rfc3339(),
                });
            }
            Err(err) => {
                logger::warning(
                    LogTag::Webserver,
                    &format!("Failed to load transactions database stats: {err}"),
                );
            }
        }

        // Known-signature bookkeeping is scoped to a subject. This snapshot describes
        // OUR history, so it asks for our own wallet -- never for any other wallet the
        // app may be watching.
        let own_subject = crate::transactions::Subject::own().ok();
        let (
            successful_count_result,
            failed_count_result,
            bootstrap_state_result,
            newest_sig_result,
            oldest_sig_result,
        ) = tokio::join!(
            db.get_successful_transactions_count(),
            db.get_failed_transactions_count(),
            db.get_bootstrap_state(),
            async {
                match own_subject.as_ref() {
                    Some(subject) => db.get_newest_known_signature(subject.clone()).await,
                    None => Ok(None),
                }
            },
            async {
                match own_subject.as_ref() {
                    Some(subject) => db.get_oldest_known_signature(subject.clone()).await,
                    None => Ok(None),
                }
            }
        );

        match successful_count_result {
            Ok(count) => stats.successful_transactions_count = count,
            Err(err) => logger::warning(
                LogTag::Webserver,
                &format!("Failed to load successful transaction count: {err}"),
            ),
        }

        match failed_count_result {
            Ok(count) => stats.failed_transactions_count = count,
            Err(err) => logger::warning(
                LogTag::Webserver,
                &format!("Failed to load failed transaction count: {err}"),
            ),
        }

        match bootstrap_state_result {
            Ok(state) => {
                bootstrap_snapshot = Some(TransactionBootstrapSnapshot {
                    full_history_completed: state.full_history_completed,
                });
            }
            Err(err) => logger::warning(
                LogTag::Webserver,
                &format!("Failed to load transactions bootstrap state: {err}"),
            ),
        }

        match newest_sig_result {
            Ok(sig) => newest_signature = sig,
            Err(err) => logger::warning(
                LogTag::Webserver,
                &format!("Failed to load newest known signature: {err}"),
            ),
        }

        match oldest_sig_result {
            Ok(sig) => oldest_signature = sig,
            Err(err) => logger::warning(
                LogTag::Webserver,
                &format!("Failed to load oldest known signature: {err}"),
            ),
        }
    }

    let success_rate = stats.success_rate();
    let failure_rate = stats.failure_rate();

    Some(TransactionsStatusSnapshot {
        running,
        system_ready,
        wallet_pubkey,
        last_signature_check,
        newest_known_signature: newest_signature,
        oldest_known_signature: oldest_signature,
        stats,
        success_rate,
        failure_rate,
        queue: queue_snapshot,
        database: database_snapshot,
        bootstrap: bootstrap_snapshot,
    })
}

#[cfg(test)]
mod tests {
    use std::future::pending;
    use std::pin::Pin;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    use super::*;

    type Figures = Option<EventsStatusSnapshot>;
    type Counted = Pin<Box<dyn Future<Output = Figures> + Send>>;

    /// Events figures that say the store holds `total_events` events.
    fn figures(total_events: i64) -> Figures {
        Some(EventsStatusSnapshot {
            running: true,
            total_events,
            events_24h: total_events,
            db_size_bytes: 0,
            category_counts: HashMap::new(),
            recent_events: Vec::new(),
        })
    }

    /// A counter of the calls made to it and a loader that answers call `n` with
    /// `figures(n)`; with `hang_after_first`, every call after the first never
    /// answers, as a recount that has not finished.
    fn loader(hang_after_first: bool) -> (Arc<AtomicUsize>, impl Fn() -> Counted + Clone) {
        let calls = Arc::new(AtomicUsize::new(0));
        let load = {
            let calls = Arc::clone(&calls);
            move || {
                let calls = Arc::clone(&calls);
                let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
                let counted: Counted = Box::pin(async move {
                    if hang_after_first && call > 1 {
                        pending::<Figures>().await;
                    }
                    figures(call as i64)
                });
                counted
            }
        };
        (calls, load)
    }

    /// A store of counted figures for one test alone, so that tests share none.
    fn store() -> &'static CountedFigures<EventsStatusSnapshot> {
        Box::leak(Box::new(CountedFigures::new(EVENTS_SNAPSHOT_TTL)))
    }

    #[tokio::test]
    async fn a_status_answer_hands_out_the_counted_events_figures_while_they_are_fresh() {
        tokio::time::pause();
        let store = store();
        let (calls, load) = loader(false);

        store.get(load.clone()).await;
        tokio::time::advance(EVENTS_SNAPSHOT_TTL - Duration::from_secs(1)).await;
        let again = store.get(load.clone()).await;

        assert_eq!(
            again.unwrap().total_events,
            1,
            "fresh figures are handed out as they were counted"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_status_answer_does_not_wait_for_stale_events_figures_to_be_counted_again() {
        tokio::time::pause();
        let store = store();
        let (calls, load) = loader(true);

        store.get(load.clone()).await;
        tokio::time::advance(EVENTS_SNAPSHOT_TTL).await;

        let stale = tokio::time::timeout(Duration::from_secs(60), store.get(load.clone()))
            .await
            .expect("an answer waits for the figures to be counted again")
            .unwrap();
        assert_eq!(
            stale.total_events, 1,
            "the answer carries the figures counted before"
        );
        tokio::task::yield_now().await;

        store.get(load.clone()).await;
        tokio::task::yield_now().await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "answers that arrive while the recount runs start no second one"
        );
    }

    #[tokio::test]
    async fn figures_counted_again_replace_the_stale_ones() {
        tokio::time::pause();
        let store = store();
        let (calls, load) = loader(false);

        store.get(load.clone()).await;
        tokio::time::advance(EVENTS_SNAPSHOT_TTL).await;
        store.get(load.clone()).await;
        tokio::task::yield_now().await;
        let fresh = store.get(load.clone()).await;

        assert_eq!(
            fresh.unwrap().total_events,
            2,
            "the recount replaced the stale figures"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "fresh figures are not counted again"
        );

        tokio::time::advance(EVENTS_SNAPSHOT_TTL).await;
        store.get(load.clone()).await;
        tokio::task::yield_now().await;
        let later = store.get(load.clone()).await;

        assert_eq!(
            later.unwrap().total_events,
            3,
            "a finished recount lets the next one start"
        );
    }

    #[tokio::test]
    async fn a_status_answer_does_not_wait_for_stale_system_metrics_to_be_refreshed() {
        tokio::time::pause();
        let store: &'static CountedFigures<SystemMetricsSnapshot> = Box::leak(Box::new(
            CountedFigures::new(Duration::from_secs(SYSTEM_METRICS_CACHE_SECS)),
        ));
        // The first count answers, every later one never does.
        let calls = Arc::new(AtomicUsize::new(0));
        let count = {
            let calls = Arc::clone(&calls);
            move || {
                let calls = Arc::clone(&calls);
                let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
                Box::pin(async move {
                    if call > 1 {
                        pending::<()>().await;
                    }
                    Some(SystemMetricsSnapshot {
                        memory_usage_mb: call as u64,
                        ..Default::default()
                    })
                })
            }
        };

        system_metrics_with(None, store, count.clone()).await;
        tokio::time::advance(Duration::from_secs(SYSTEM_METRICS_CACHE_SECS + 1)).await;

        let stale = tokio::time::timeout(
            Duration::from_secs(60),
            system_metrics_with(None, store, count.clone()),
        )
        .await
        .expect("an answer waits for the system metrics to be refreshed");

        assert_eq!(
            stale.memory_usage_mb, 1,
            "the answer carries the metrics read before"
        );
        tokio::task::yield_now().await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "a stale answer starts one refresh"
        );
    }
}
