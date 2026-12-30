// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! The service that owns the Helius fast path.
//!
//! The stack is not started at boot. It starts when the first active copy task
//! exists and stops when the last one is paused or deleted: an open
//! preconfirmation subscription bills a slot minimum for as long as it lives, and
//! a bot that watches nothing must not pay to watch nothing. Adding, pausing or
//! deleting a task while the stack runs only re-subscribes — the caches and the
//! Sender client stay up, so the first copy after a change is already warm.
//!
//! # One wallet list
//!
//! The streams watch the targets of the active copy tasks, plus the wallets
//! named in `[helius].watched_wallets`. The task table is the primary source, so
//! the dashboard and the subscription cannot drift apart.
//!
//! # No key, no stack
//!
//! An enabled section without an API key is the state of a fresh install. The
//! supervisor says so once and then waits quietly for the key to be entered;
//! nothing about it blocks the boot of the bot or of the dashboard.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, watch, Notify};
use tokio::task::JoinHandle;

use crate::chains::solana::solana_sdk::signature::Keypair;
use crate::config::{get_config_clone, HeliusConfig};
use crate::logger::{self, LogTag};
use crate::services::{Service, ServiceHealth, ServiceMetrics};

use super::consumer::{
    log_outcome_throttled, CopyEngine, CopyOutcome, EngineSettings, PaperCopy, TaskRegistry,
    TaskSnapshot, UnparsedLogThrottle, UNPARSED_LOG_WINDOW,
};
use super::decoder::{AltCache, TargetDecoder};
use super::ledger::LiveCopy;
use super::reconcile::{LandedPosition, LandedPositionSink, ReconcileConfig, Reconciler};
use super::sender::SenderConfig;
use super::stream::{CopySignal, Ingest, IngestConfig};
use super::telemetry::LatencyKillSwitch;
use super::HeliusRuntime;

/// How often the supervisor re-reads the task table.
const TASK_REFRESH: Duration = Duration::from_secs(3);
/// How long the stack waits before it looks for a task again.
const IDLE_WAIT: Duration = Duration::from_secs(5);
/// How long an unresolved lookup table may block a decode.
const ALT_TIMEOUT: Duration = Duration::from_millis(250);
/// How often the Sender connection is pinged while the stack runs.
///
/// The Sender client drops an idle connection after 90 seconds, so a copy that
/// arrives later than that pays the handshake on the hot path. Half the idle
/// time leaves room for one lost ping.
const WARM_INTERVAL: Duration = Duration::from_secs(30);

/// Why the stack came down.
#[derive(Debug, PartialEq, Eq)]
enum Stop {
    Shutdown,
    NoTasks,
    /// A live task appeared while the stack ran without a signing key.
    Restart,
    /// The section is enabled but carries no API key yet.
    Unconfigured(String),
    Failed(String),
}

/// The Helius copy service.
pub struct HeliusCopyService;

impl HeliusCopyService {
    fn rpc_url(config: &HeliusConfig) -> String {
        format!("https://mainnet.helius-rpc.com/?api-key={}", config.api_key)
    }

    pub(crate) fn sender_config(config: &HeliusConfig) -> SenderConfig {
        SenderConfig {
            api_key: config.api_key.clone(),
            region: config.sender_region(),
            mev_protect: config.sender_mev_protect,
            swqos_only: config.sender_swqos_only,
            tip_lamports: config.sender_tip_lamports,
            compute_unit_limit: config.sender_compute_unit_limit,
            compute_unit_price: config.sender_compute_unit_price,
            rebroadcast_interval: Duration::from_millis(config.sender_rebroadcast_ms),
            max_attempts: config.sender_max_attempts,
        }
    }

    fn ingest_config(config: &HeliusConfig, wallets: Vec<String>) -> IngestConfig {
        IngestConfig {
            api_key: config.api_key.clone(),
            wallets,
            allow_bam: config.include_bam,
            channel_capacity: config.signal_queue_capacity,
            dedupe_ttl: Duration::from_secs(config.dedupe_ttl_secs),
            dedupe_capacity: config.dedupe_capacity,
            ws_endpoint: config.ws_endpoint.clone(),
            laserstream_ws_endpoint: config.laserstream_ws_endpoint.clone(),
            ping_interval: Duration::from_secs(config.keepalive_ping_secs),
            preconf_enabled: config.preconf_enabled,
            preprocessed_enabled: config.preprocessed_enabled,
            laserstream_enabled: config.laserstream_enabled,
            include_slot_status: config.include_slot_status,
        }
    }
}

#[async_trait::async_trait]
impl Service for HeliusCopyService {
    fn name(&self) -> &'static str {
        "helius_copy"
    }

    fn priority(&self) -> i32 {
        // Start after the copy service so a live task already exists when the
        // supervisor first looks for one.
        152
    }

    fn dependencies(&self) -> Vec<&'static str> {
        vec![
            "wallet_watch",
            "filtering",
            "positions",
            "wallet",
            "pools",
            "copy_trading",
        ]
    }

    fn is_enabled(&self) -> bool {
        crate::global::is_initialization_complete()
            && get_config_clone().helius.enabled
            && crate::chains::access::active_has(
                crate::chains::access::Capability::WatchOtherWallets,
            )
    }

    async fn start(
        &mut self,
        shutdown: Arc<Notify>,
        _monitor: tokio_metrics::TaskMonitor,
    ) -> crate::Result<Vec<JoinHandle<()>>> {
        Ok(vec![tokio::spawn(supervise(shutdown))])
    }

    async fn health(&self) -> ServiceHealth {
        ServiceHealth::Healthy
    }

    async fn metrics(&self) -> ServiceMetrics {
        ServiceMetrics::default()
    }
}

async fn supervise(shutdown: Arc<Notify>) {
    // An enabled section without a key is reported once per outage, not on every
    // pass: the operator reads it, enters the key, and the stack starts by itself.
    let mut waiting_reported = false;
    loop {
        let tasks = active_tasks().await;
        if tasks.is_empty() {
            tokio::select! {
                _ = shutdown.notified() => return,
                _ = tokio::time::sleep(IDLE_WAIT) => continue,
            }
        }

        let outcome = run_stack(tasks, &shutdown).await;
        if !matches!(outcome, Stop::Unconfigured(_)) {
            waiting_reported = false;
        }
        match outcome {
            Stop::Shutdown => return,
            Stop::NoTasks | Stop::Restart => continue,
            Stop::Unconfigured(reason) => {
                if waiting_reported {
                    logger::debug(LogTag::Trader, &format!("helius_copy waiting: {reason}"));
                } else {
                    logger::info(
                        LogTag::Trader,
                        &format!(
                            "helius_copy waiting: {reason}; enter it in the dashboard to start the fast path"
                        ),
                    );
                    waiting_reported = true;
                }
                tokio::select! {
                    _ = shutdown.notified() => return,
                    _ = tokio::time::sleep(IDLE_WAIT) => continue,
                }
            }
            Stop::Failed(reason) => {
                logger::error(LogTag::Trader, &format!("helius_copy stopped: {reason}"));
                // A rejected config is not transient; wait for the operator to fix
                // it rather than retrying the same failure every few seconds.
                tokio::select! {
                    _ = shutdown.notified() => return,
                    _ = tokio::time::sleep(Duration::from_secs(30)) => continue,
                }
            }
        }
    }
}

/// The copy tasks that are enabled and not paused.
async fn active_tasks() -> Vec<crate::trader::copy::CopyTask> {
    let chain = crate::chains::active_chain();
    let Ok(database) = crate::trader::copy::CopyDatabase::shared(chain) else {
        return Vec::new();
    };
    match database.list_tasks().await {
        Ok(tasks) => tasks
            .into_iter()
            .filter(|task| task.enabled && task.pause_reason.is_none())
            .collect(),
        Err(error) => {
            logger::warning(
                LogTag::Trader,
                &format!("helius_copy cannot read copy tasks: {error}"),
            );
            Vec::new()
        }
    }
}

fn snapshots(tasks: &[crate::trader::copy::CopyTask]) -> Vec<TaskSnapshot> {
    tasks
        .iter()
        .filter_map(TaskSnapshot::from_task)
        .filter(|snapshot| snapshot.is_runnable())
        .collect()
}

/// Every wallet the streams subscribe to: the targets of the active copy tasks,
/// then the extra wallets of the config. A wallet is listed once, whatever mix
/// of tasks and config names it.
fn watched(tasks: &[crate::trader::copy::CopyTask], extra: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    tasks
        .iter()
        .filter(|task| task.enabled && task.pause_reason.is_none())
        .map(|task| task.target_address.clone())
        .chain(extra.iter().cloned())
        .filter(|address| seen.insert(address.clone()))
        .collect()
}

/// Whether only paper tasks are active, so a signing key is not needed yet.
fn paper_only(tasks: &[TaskSnapshot]) -> bool {
    tasks.iter().all(|snapshot| snapshot.paper)
}

async fn run_stack(initial: Vec<crate::trader::copy::CopyTask>, shutdown: &Arc<Notify>) -> Stop {
    let config = get_config_clone().helius;
    if config.api_key.trim().is_empty() {
        return Stop::Unconfigured("the helius section is enabled but has no api_key".to_owned());
    }
    if let Err(error) = config.validate() {
        return Stop::Failed(format!("invalid helius config: {error}"));
    }

    let rpc_url = HeliusCopyService::rpc_url(&config);
    let sender_config = HeliusCopyService::sender_config(&config);
    let mut wallets = watched(&initial, &config.watched_wallets);
    if wallets.is_empty() {
        return Stop::Failed("no copy task names a copyable wallet".to_owned());
    }

    // A paper task sends nothing and needs no key to sign with. A live task does:
    // without a configured key there is nothing to sign a copy with, and the
    // stack says so rather than signing with a wallet that owns nothing.
    let ephemeral_payer = paper_only(&snapshots(&initial));
    let payer = match crate::chains::solana::accounts::signing::configured_keypair_async().await {
        Ok(payer) => Arc::new(payer),
        Err(_) if ephemeral_payer => {
            logger::info(
                LogTag::Trader,
                "helius_copy: no signing key configured, paper tasks only",
            );
            Arc::new(Keypair::new())
        }
        Err(error) => return Stop::Failed(format!("no signing key for live copies: {error}")),
    };

    let (stop_tx, stop_rx) = watch::channel(false);
    {
        let shutdown = Arc::clone(shutdown);
        let stop_tx = stop_tx.clone();
        tokio::spawn(async move {
            shutdown.notified().await;
            let _ = stop_tx.send(true);
        });
    }

    // The runtime is started without streams: the supervisor owns the stream
    // lifecycle so it can re-subscribe without restarting the caches.
    let runtime = match HeliusRuntime::start(
        sender_config,
        IngestConfig {
            wallets: Vec::new(),
            ..HeliusCopyService::ingest_config(&config, Vec::new())
        },
        rpc_url.clone(),
        Duration::from_millis(config.blockhash_poll_ms),
        Duration::from_millis(config.priority_fee_poll_ms),
        config.priority_fee_level.clone(),
        stop_rx.clone(),
    ) {
        Ok(runtime) => Arc::new(runtime),
        Err(error) => return Stop::Failed(error),
    };

    // The Sender connection stays warm for exactly as long as the stack does:
    // the loop follows the same stop signal as the caches and the streams, so it
    // ends when the last copy task is paused or deleted, and on a shutdown.
    warm_sender(&runtime, stop_rx.clone());

    let tasks = TaskRegistry::new();
    tasks.replace(snapshots(&initial));

    let engine = CopyEngine::new(
        Arc::clone(&runtime),
        TargetDecoder::new(AltCache::shared(), rpc_url.clone(), ALT_TIMEOUT),
        Arc::clone(&tasks),
        Arc::clone(&runtime.dedupe),
        payer,
        EngineSettings {
            auto_exit_on_target_fail: config.auto_exit_on_target_fail,
            allow_router_fallback: config.allow_router_fallback,
            max_entry_premium_pct: config.max_entry_premium_pct,
            kill_switch: LatencyKillSwitch {
                max_slot_lag: config.max_slot_lag,
                max_processing_ms: config.max_processing_ms,
            },
        },
    );
    let reconciler = Reconciler::new(
        Arc::clone(&engine),
        rpc_url.clone(),
        ReconcileConfig::default(),
        Some(Arc::new(BookSink {
            engine: Arc::clone(&engine),
        })),
    );

    // The receive loops hand frames over and never wait; one worker owns decode
    // and send. The queue is bounded so a stalled worker drops frames instead of
    // blocking a socket that Helius disconnects when it backs up.
    let (tx, rx) = mpsc::channel::<CopySignal>(config.signal_queue_capacity);
    let consumer = tokio::spawn(consume(
        Arc::clone(&engine),
        reconciler,
        rx,
        stop_rx.clone(),
    ));

    let mut forwarder =
        match runtime.subscribe(HeliusCopyService::ingest_config(&config, wallets.clone())) {
            Ok(ingest) => Some(tokio::spawn(forward(ingest, tx.clone()))),
            Err(error) => {
                consumer.abort();
                let _ = stop_tx.send(true);
                return Stop::Failed(error);
            }
        };

    logger::info(
        LogTag::Trader,
        &format!(
            "helius_copy started: region={} wallets={} preconf={} preprocessed={} bam={} laserstream={} router_fallback={}",
            config.sender_region,
            wallets.len(),
            config.preconf_enabled,
            config.preprocessed_enabled,
            config.include_bam,
            config.laserstream_enabled,
            config.allow_router_fallback
        ),
    );

    if config.credit_usage_logging {
        // Both caches bill per request; the streams bill per message and per
        // slot minimum. Show the floor so a bad poll interval is visible before
        // it eats the monthly plan.
        let blockhash_per_minute = 60_000 / config.blockhash_poll_ms.max(1);
        let fee_per_minute = 60_000 / config.priority_fee_poll_ms.max(1);
        logger::info(
            LogTag::Trader,
            &format!(
                "helius_copy credits: blockhash={blockhash_per_minute}/min priority_fee={fee_per_minute}/min per minute"
            ),
        );
    }
    if config.pure_copy_mode() {
        logger::info(
            LogTag::Trader,
            "helius_copy pure mode: screener discovery and pool polling are paused; pools of held positions keep being priced",
        );
    }

    let mut stop = stop_rx.clone();
    let outcome = loop {
        tokio::select! {
            _ = shutdown.notified() => break Stop::Shutdown,
            _ = stop.changed() => break Stop::Shutdown,
            _ = tokio::time::sleep(TASK_REFRESH) => {
                let refreshing = active_tasks().await;
                if refreshing.is_empty() {
                    break Stop::NoTasks;
                }
                let current = snapshots(&refreshing);
                if ephemeral_payer && !paper_only(&current) {
                    // A live task appeared: the stack has to be rebuilt around a
                    // configured signing key.
                    break Stop::Restart;
                }
                tasks.replace(current);
                let next = watched(&refreshing, &config.watched_wallets);
                if next != wallets {
                    logger::info(
                        LogTag::Trader,
                        &format!("helius_copy resubscribe: wallets={}", next.len()),
                    );
                    wallets = next;
                    if let Some(handle) = forwarder.take() {
                        handle.abort();
                    }
                    match runtime.subscribe(HeliusCopyService::ingest_config(&config, wallets.clone())) {
                        Ok(ingest) => {
                            forwarder = Some(tokio::spawn(forward(ingest, tx.clone())));
                        }
                        Err(error) => break Stop::Failed(error),
                    }
                }
            }
        }
    };

    drop(tx);
    if let Some(handle) = forwarder.take() {
        handle.abort();
    }
    consumer.abort();
    let _ = stop_tx.send(true);
    logger::info(LogTag::Trader, &format!("helius_copy stopped: {outcome:?}"));
    outcome
}

/// Keep the runtime's Sender connection warm until `stop` flips.
///
/// The loop ends on its own when the stack stops: a ping that is in flight runs
/// to its short timeout, and no further one is sent. The handle is returned
/// for a caller that wants to wait for that.
fn warm_sender(runtime: &HeliusRuntime, stop: watch::Receiver<bool>) -> JoinHandle<()> {
    tokio::spawn(runtime.sender.clone().warm_loop(WARM_INTERVAL, stop))
}

async fn forward(mut ingest: Ingest, tx: mpsc::Sender<CopySignal>) {
    while let Some(signal) = ingest.signals.recv().await {
        if tx.send(signal).await.is_err() {
            return;
        }
    }
}

/// Take signals off the queue until the stack stops.
///
/// A signal is handled to its end before the next one is taken: the copy path
/// is sequential on purpose, so a slow route delays the queue instead of racing
/// the copy behind it for the same pool state.
async fn consume(
    engine: Arc<CopyEngine>,
    reconciler: Arc<Reconciler>,
    mut signals: mpsc::Receiver<CopySignal>,
    shutdown: watch::Receiver<bool>,
) {
    // Unparsed skips are summarized per source, so a spamming target cannot
    // drown the copy decisions in one info line per transaction.
    let unparsed = UnparsedLogThrottle::new(UNPARSED_LOG_WINDOW);
    while let Some(signal) = signals.recv().await {
        if *shutdown.borrow() {
            return;
        }
        let outcome = engine.handle(signal.clone()).await;
        log_outcome_throttled(&unparsed, signal.source.id(), &outcome);
        if let CopyOutcome::Paper(copy) = &outcome {
            record_paper(copy);
        }
        // A live copy belongs to the ledger from the moment it is sent. The
        // chain's answer to it arrives later and settles the same row.
        let live = LiveCopy::submitted(&outcome);
        if let Some(copy) = &live {
            record_live(copy.record().clone());
        }
        reconciler.spawn(&signal, &outcome, live, shutdown.clone());
    }
}

/// The positions book behind the fast path.
///
/// A landed copy of a task that owns its exits is booked as the open round of
/// its token, so the exit rules own it. The booking runs on its own task: the
/// tracker is not held up by the store, and a booking that fails is logged for
/// the operator — the tokens are in the wallet's history either way.
struct BookSink {
    engine: Arc<CopyEngine>,
}

impl LandedPositionSink for BookSink {
    fn record(&self, position: LandedPosition) {
        let engine = Arc::clone(&self.engine);
        tokio::spawn(async move {
            if let Err(error) = engine.book(position).await {
                logger::warning(LogTag::Trader, &format!("helius_copy book failed: {error}"));
            }
        });
    }
}

/// Hand a live copy of the fast path to the copy ledger.
///
/// The store is written off the copy path, which must not wait on it. The copy
/// is already sent, so a write that fails leaves nothing to undo: it is logged
/// for the operator, as a paper copy that fails to book is.
pub(super) fn record_live(outcome: crate::trader::copy::CopyOutcome) {
    tokio::spawn(async move {
        if let Err(error) = crate::trader::copy::record_fast_path(outcome).await {
            logger::warning(
                LogTag::Trader,
                &format!("helius_copy live copy failed to record: {error}"),
            );
        }
    });
}

/// Hand a paper task's copy to the paper pipeline.
///
/// The pipeline records it in the paper book exactly as it records a copy that
/// arrived over the wallet watcher: the task's own sizing, its own fill quote and
/// its own P&L. It runs on its own task because the copy path must not wait on
/// the store.
fn record_paper(copy: &PaperCopy) {
    let Ok(database) = crate::trader::copy::CopyDatabase::shared(crate::chains::active_chain())
    else {
        logger::warning(
            LogTag::Trader,
            "helius_copy paper copy dropped: the copy store is closed",
        );
        return;
    };
    let activity = copy.activity();
    tokio::spawn(async move {
        if let Err(error) = crate::trader::copy::book_observed(&database, &activity).await {
            logger::warning(
                LogTag::Trader,
                &format!("helius_copy paper copy failed: {error}"),
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chains::solana::solana_sdk::pubkey::Pubkey;

    fn task(id: i64, wallet: &str, enabled: bool) -> crate::trader::copy::CopyTask {
        crate::trader::copy::CopyTask {
            id,
            chain: crate::chains::ChainId::Solana,
            target_address: wallet.to_owned(),
            label: None,
            enabled,
            mode: crate::trader::paper::TradingMode::Paper,
            sizing: crate::trader::copy::SizingMode::Fixed { sol: 0.1 },
            exit_mode: crate::trader::copy::ExitMode::Mirror,
            exit_policy_overrides: Default::default(),
            max_native_per_trade: 0.1,
            max_native_per_token: 0.1,
            total_budget_native: 0.1,
            min_target_trade_native: None,
            max_target_trade_native: None,
            buy_once_per_token: false,
            slippage_pct: 1.0,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            require_filter_pass: None,
            copy_stable_quoted: None,
            pause_reason: None,
            paused_at: None,
            paper_started_at: None,
        }
    }

    #[test]
    fn the_refresh_is_slower_than_a_tick_but_faster_than_a_slot_miss() {
        assert!(TASK_REFRESH > Duration::from_secs(1));
        assert!(TASK_REFRESH <= Duration::from_secs(5));
    }

    #[test]
    fn the_streams_watch_the_active_tasks_and_the_configured_wallets() {
        let tasks = vec![
            task(1, "wallet-a", true),
            task(2, "wallet-a", true),
            task(3, "wallet-paused", false),
        ];
        let extra = vec!["wallet-extra".to_owned(), "wallet-a".to_owned()];
        assert_eq!(
            watched(&tasks, &extra),
            vec!["wallet-a".to_owned(), "wallet-extra".to_owned()]
        );
        // Nothing configured: the tasks alone are the subscription.
        assert_eq!(watched(&tasks, &[]), vec!["wallet-a".to_owned()]);
    }

    #[test]
    fn only_paper_tasks_need_no_signing_key() {
        let wallet = Pubkey::new_unique().to_string();
        assert!(paper_only(&snapshots(&[task(1, &wallet, true)])));
        let mut live = task(2, &wallet, true);
        live.mode = crate::trader::paper::TradingMode::Live;
        assert!(!paper_only(&snapshots(&[live.clone()])));

        // A mix of paper and live tasks signs with a key.
        let paper = task(3, &wallet, true);
        assert!(!paper_only(&snapshots(&[paper, live])));
    }

    #[test]
    fn the_ingest_opens_only_the_streams_the_config_enables() {
        let config = HeliusConfig {
            preconf_enabled: false,
            preprocessed_enabled: false,
            ..HeliusConfig::default()
        };
        let ingest = HeliusCopyService::ingest_config(&config, vec!["wallet".to_owned()]);
        assert!(!ingest.preconf_enabled);
        assert!(!ingest.preprocessed_enabled);
        assert!(ingest.laserstream_enabled);

        let config = HeliusConfig {
            preconf_enabled: false,
            ..HeliusConfig::default()
        };
        let ingest = HeliusCopyService::ingest_config(&config, Vec::new());
        assert!(!ingest.preconf_enabled);
        assert!(ingest.preprocessed_enabled);
        assert!(ingest.laserstream_enabled);
    }

    #[tokio::test(start_paused = true)]
    async fn the_sender_is_kept_warm_only_while_the_stack_runs() {
        // The stack's stop pre-dates the warm loop, so the loop ends without
        // reaching Sender. A loop wired to a stop it never sees would run on
        // until this timeout.
        let (stop_tx, stop_rx) = watch::channel(false);
        stop_tx.send(true).expect("the warm loop is listening");
        let dedupe = Arc::new(crate::helius::dedupe::SignatureDedupe::new(
            Duration::from_secs(60),
            128,
        ));
        let runtime = HeliusRuntime::stub(dedupe);

        let warmer = warm_sender(&runtime, stop_rx);
        tokio::time::timeout(Duration::from_secs(600), warmer)
            .await
            .expect("the stack's stop signal ends the warm loop")
            .expect("the warm loop is not cancelled");
    }
}
