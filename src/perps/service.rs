// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! The perps copy service: it turns the fills of the watched wallets into positions
//! on the user's own account.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::{mpsc, watch, Mutex as AsyncMutex, Notify};
use tokio::task::JoinHandle;
use tokio::time::{interval_at, Instant, MissedTickBehavior};

use crate::chains::evm::primitives::hex_decode;
use crate::config::{get_config_clone, PerpsConfig};
use crate::logger::{self, LogTag};
use crate::secure_storage::{decrypt_private_key, EncryptedData};
use crate::services::{Service, ServiceHealth, ServiceMetrics};
use crate::trader::paper::TradingMode;

use super::actions::OrderOutcome;
use super::api::{HyperliquidApi, Network};
use super::book::{NewSignal, PerpsBook, StoredAgent};
use super::executor::{self, Exchange, ExecutionReport, LiveExecutor, OrderRequest};
use super::info::{self, AccountState, MarketInfo};
use super::limits::Guards;
use super::mirror::{decide, Limits, MirrorInput, SkipReason};
use super::paper;
use super::reconcile::{close_orphans, reconcile_positions};
use super::signal::classify;
use super::signer::AgentSigner;
use super::state::SharedState;
use super::stream::{self, StreamConfig, StreamEvent};
use super::telemetry::Telemetry;
use super::types::{PerpsPosition, PerpsTask, PositionStatus, SignalKind, SourceFill, SourceSignal};
use super::{now_ms, redact};

/// How long the service waits before it looks for work again.
const IDLE_WAIT: Duration = Duration::from_secs(5);
/// How often the states of the watched wallets and the own account are fetched.
const POLL_INTERVAL: Duration = Duration::from_secs(3);
/// How often open positions are compared with the exchange and with their sources.
const RECONCILE_INTERVAL: Duration = Duration::from_secs(10);
/// The longest a poll request may take.
const POLL_TIMEOUT: Duration = Duration::from_millis(2_500);
/// The longest the state of a source may take when a fill needs it at once.
const SOURCE_REFRESH_TIMEOUT: Duration = Duration::from_millis(1_200);
/// The pause between two attempts to close a position.
const CLOSE_RETRY_DELAY: Duration = Duration::from_secs(1);
/// How often a close that did not fill is tried again before it stays pending.
const CLOSE_RETRIES: usize = 5;
/// Every n-th poll asks for the prices when the stream has not sent any for a while.
const MIDS_EVERY: u64 = 5;
/// Prices older than this are fetched although the stream is connected.
const MIDS_MAX_AGE_MS: i64 = 10_000;
/// Every n-th poll asks for the sub-accounts of the watched wallets.
const SUB_ACCOUNTS_EVERY: u64 = 10;
/// Every n-th poll asks for the market list.
const MARKETS_EVERY: u64 = 100;
/// Why a position is closed when its source no longer holds the market.
const SOURCE_FLAT: &str = "source_flat";
/// How many stream events wait to be handled.
const STREAM_BUFFER: usize = 256;
/// The same warning is written at most once in this span.
const WARNING_PAUSE_MS: i64 = 60_000;

/// The account the perps module trades on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub network: Network,
    pub account_address: String,
    pub vault_address: String,
}

impl Settings {
    /// The network and the addresses from the configuration; addresses are lower-cased.
    pub fn from_config(config: &PerpsConfig) -> Self {
        Settings {
            network: Network::parse(&config.network).unwrap_or(Network::Mainnet),
            account_address: config.account_address.trim().to_ascii_lowercase(),
            vault_address: config.vault_address.trim().to_ascii_lowercase(),
        }
    }

    /// The address whose positions are traded: the sub-account when one is set, else the account.
    pub fn trading_address(&self) -> &str {
        if self.vault_address.is_empty() {
            &self.account_address
        } else {
            &self.vault_address
        }
    }

    /// The sub-account as the signer needs it.
    fn vault_bytes(&self) -> Option<[u8; 20]> {
        let digits = self
            .vault_address
            .strip_prefix("0x")
            .or_else(|| self.vault_address.strip_prefix("0X"))?;
        if digits.len() != 40 {
            return None;
        }
        let bytes = hex_decode(digits)?;
        <[u8; 20]>::try_from(bytes.as_slice()).ok()
    }
}

/// What Screeny asks the exchange about markets and accounts.
#[async_trait]
pub trait InfoSource: Send + Sync {
    /// The tradable markets with their size step and the highest leverage.
    async fn markets(&self) -> Result<Vec<MarketInfo>, String>;
    /// The open positions and the margin of one account.
    async fn account(&self, user: &str) -> Result<AccountState, String>;
    /// The open positions and the margin of the account the module trades on, with
    /// the balance that backs them: in a unified account that is the spot balance.
    async fn own_account(&self, user: &str) -> Result<AccountState, String>;
    /// The current prices of all markets.
    async fn mids(&self) -> Result<HashMap<String, f64>, String>;
    /// The sub-accounts of one account.
    async fn sub_accounts(&self, user: &str) -> Result<Vec<String>, String>;
}

#[async_trait]
impl InfoSource for HyperliquidApi {
    async fn markets(&self) -> Result<Vec<MarketInfo>, String> {
        info::meta(self)
            .await
            .map_err(|error| redact(&error.to_string()))
    }

    async fn account(&self, user: &str) -> Result<AccountState, String> {
        info::clearinghouse_state(self, user)
            .await
            .map_err(|error| redact(&error.to_string()))
    }

    async fn own_account(&self, user: &str) -> Result<AccountState, String> {
        info::own_account(self, user)
            .await
            .map_err(|error| redact(&error.to_string()))
    }

    async fn mids(&self) -> Result<HashMap<String, f64>, String> {
        info::all_mids(self)
            .await
            .map_err(|error| redact(&error.to_string()))
    }

    async fn sub_accounts(&self, user: &str) -> Result<Vec<String>, String> {
        info::sub_accounts(self, user)
            .await
            .map_err(|error| redact(&error.to_string()))
    }
}

/// Everything the copy path shares: the book, the state, the guards and the exchange.
pub struct Engine {
    book: PerpsBook,
    info: Arc<dyn InfoSource>,
    settings: Settings,
    limits: Limits,
    state: Arc<SharedState>,
    guards: Arc<Guards>,
    telemetry: Arc<Telemetry>,
    exchange: RwLock<Option<Arc<dyn Exchange>>>,
    /// What the book held when the exchange was built last: `(stored_at_ms, ciphertext)`.
    agent: Mutex<Option<(i64, String)>>,
    /// The known sub-accounts of every watched wallet.
    sub_accounts: Mutex<HashMap<String, Vec<String>>>,
    /// One order path at a time.
    trading: AsyncMutex<()>,
    close_delay: Duration,
}

fn lock_read<T>(lock: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(PoisonError::into_inner)
}

fn lock_write<T>(lock: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(PoisonError::into_inner)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Engine {
    pub fn new(
        book: PerpsBook,
        info: Arc<dyn InfoSource>,
        settings: Settings,
        limits: Limits,
    ) -> Self {
        Engine {
            book,
            info,
            settings,
            limits,
            state: Arc::new(SharedState::new()),
            guards: Arc::new(Guards::new()),
            telemetry: Arc::new(Telemetry::new()),
            exchange: RwLock::new(None),
            agent: Mutex::new(None),
            sub_accounts: Mutex::new(HashMap::new()),
            trading: AsyncMutex::new(()),
            close_delay: CLOSE_RETRY_DELAY,
        }
    }

    /// Trade through this exchange instead of the stored API wallet.
    pub fn with_exchange(self, exchange: Arc<dyn Exchange>) -> Self {
        *lock_write(&self.exchange) = Some(exchange);
        self
    }

    /// The pause between two attempts to close a position.
    pub fn with_close_delay(mut self, delay: Duration) -> Self {
        self.close_delay = delay;
        self
    }

    pub fn book(&self) -> &PerpsBook {
        &self.book
    }

    pub fn state(&self) -> &SharedState {
        &self.state
    }

    pub fn guards(&self) -> &Guards {
        &self.guards
    }

    pub fn telemetry(&self) -> &Telemetry {
        &self.telemetry
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// The exchange orders go through, if one is set.
    pub fn exchange(&self) -> Option<Arc<dyn Exchange>> {
        lock_read(&self.exchange).clone()
    }

    /// Remember the sub-accounts of a watched wallet: their fills belong to its task.
    pub fn learn_sub_accounts(&self, master: &str, subs: Vec<String>) {
        let master = master.trim().to_ascii_lowercase();
        let mut list: Vec<String> = subs
            .into_iter()
            .map(|sub| sub.trim().to_ascii_lowercase())
            .filter(|sub| !sub.is_empty() && *sub != master)
            .collect();
        list.sort();
        list.dedup();
        let mut known = lock(&self.sub_accounts);
        if list.is_empty() {
            known.remove(&master);
        } else {
            known.insert(master, list);
        }
    }

    /// The sub-accounts known for a watched wallet.
    fn sub_accounts_of(&self, master: &str) -> Vec<String> {
        lock(&self.sub_accounts)
            .get(&master.trim().to_ascii_lowercase())
            .cloned()
            .unwrap_or_default()
    }

    /// The task a fill belongs to: the one that watches the wallet itself or one of its
    /// sub-accounts. Whether the task is enabled is decided afterwards.
    fn task_for(&self, tasks: &[PerpsTask], address: &str) -> Option<PerpsTask> {
        let address = address.trim().to_ascii_lowercase();
        tasks
            .iter()
            .find(|task| {
                task.address.eq_ignore_ascii_case(&address)
                    || self
                        .sub_accounts_of(&task.address)
                        .iter()
                        .any(|sub| *sub == address)
            })
            .cloned()
    }

    /// Build the exchange again when the stored API wallet has changed.
    pub async fn reload_exchange(&self) {
        let stored = match self.book.load_agent().await {
            Ok(stored) => stored,
            Err(error) => {
                logger::warning(
                    LogTag::Perps,
                    &format!("the stored API wallet could not be read: {error}"),
                );
                return;
            }
        };
        let fingerprint = stored
            .as_ref()
            .map(|agent| (agent.stored_at_ms, agent.ciphertext.clone()));
        {
            let mut current = lock(&self.agent);
            if *current == fingerprint {
                return;
            }
            *current = fingerprint;
        }
        let exchange = stored.and_then(|agent| exchange_from_agent(&agent, &self.settings));
        *lock_write(&self.exchange) = exchange;
    }

    /// Close a position completely, with the given reason.
    pub async fn close(&self, position: &PerpsPosition, reason: &str) -> Result<bool, String> {
        let _trading = self.trading.lock().await;
        self.close_locked(position, reason, CLOSE_RETRIES).await
    }

    /// Close a position; the caller holds the trading lock.
    async fn close_locked(
        &self,
        position: &PerpsPosition,
        reason: &str,
        retries: usize,
    ) -> Result<bool, String> {
        let task = self.close_task(position).await?;
        if position.mode == TradingMode::Paper {
            return paper::close_whole(&self.book, &self.state, &task, position, reason, now_ms())
                .await;
        }
        let Some(exchange) = self.trading_exchange() else {
            return Err("no API wallet is stored".to_owned());
        };
        executor::close_whole(
            exchange.as_ref(),
            &self.book,
            &self.state,
            &task,
            position,
            reason,
            retries,
            self.close_delay,
        )
        .await
    }

    /// The task a position belongs to. A task that was deleted or moved to the other mode
    /// cannot close it, so the settings of the position stand in.
    async fn close_task(&self, position: &PerpsPosition) -> Result<PerpsTask, String> {
        let stored = self
            .book
            .get_task(position.task_id)
            .await
            .map_err(|error| error.to_string())?;
        if let Some(task) = stored.filter(|task| task.mode == position.mode) {
            return Ok(task);
        }
        Ok(PerpsTask {
            id: position.task_id,
            name: String::new(),
            address: String::new(),
            coins: vec![position.coin.clone()],
            enabled: false,
            mode: position.mode,
            margin_per_trade_usdc: 0.0,
            max_leverage: position.leverage,
            min_source_notional_usdc: 0.0,
            slippage_pct: 0.0,
            close_slippage_pct: 0.01,
            created_at_ms: position.opened_at_ms,
            updated_at_ms: position.opened_at_ms,
        })
    }

    /// The exchange with the error counting of the guards around it.
    fn trading_exchange(&self) -> Option<Arc<dyn Exchange>> {
        self.exchange().map(|inner| {
            Arc::new(CountingExchange {
                inner,
                guards: Arc::clone(&self.guards),
            }) as Arc<dyn Exchange>
        })
    }

    /// Fetch the state of a source at once, for a fill that cannot wait for the next poll.
    async fn refresh_source(&self, address: &str) {
        match tokio::time::timeout(SOURCE_REFRESH_TIMEOUT, self.info.account(address)).await {
            Ok(Ok(state)) => self.state.set_source(address, state),
            Ok(Err(error)) => logger::warning(
                LogTag::Perps,
                &format!(
                    "the state of a source could not be fetched: {}",
                    redact(&error)
                ),
            ),
            Err(_) => logger::warning(
                LogTag::Perps,
                "the state of a source took too long to answer",
            ),
        }
    }
}

/// Counts what the exchange answers on the order path: three refusals in a row pause
/// further openings. Setting the leverage neither counts nor resets.
struct CountingExchange {
    inner: Arc<dyn Exchange>,
    guards: Arc<Guards>,
}

#[async_trait]
impl Exchange for CountingExchange {
    async fn set_leverage(&self, asset: u32, leverage: u32) -> Result<(), String> {
        self.inner.set_leverage(asset, leverage).await
    }

    async fn place_order(&self, order: &OrderRequest) -> Result<OrderOutcome, String> {
        let outcome = self.inner.place_order(order).await;
        match &outcome {
            Ok(OrderOutcome::Filled { .. }) | Ok(OrderOutcome::Resting { .. }) => {
                self.guards.record_exchange_ok()
            }
            Ok(OrderOutcome::Rejected(_)) | Err(_) => {
                self.guards.record_exchange_error(now_ms())
            }
        }
        outcome
    }
}

/// Trade one fill of a watched wallet. `Ok(None)` means the fill is none of Screeny's
/// business: no task watches the wallet, the task is off, or the fill was seen before.
pub(crate) async fn process_fill(
    ctx: &Engine,
    fill: SourceFill,
) -> Result<Option<String>, String> {
    let tasks = ctx
        .book
        .list_tasks()
        .await
        .map_err(|error| error.to_string())?;
    let Some(task) = ctx.task_for(&tasks, &fill.address) else {
        return Ok(None);
    };
    if !task.enabled {
        return Ok(None);
    }

    let _trading = ctx.trading.lock().await;
    let address = fill.address.trim().to_ascii_lowercase();
    let signal = classify(&fill);
    let live = task.mode == TradingMode::Live;

    // What is known without a request or a write.
    let early = if !task.watches(&fill.coin) {
        Some(("skipped", Some(SkipReason::NotWatched.as_str())))
    } else if live && ctx.settings.trading_address().is_empty() {
        Some(("no_account", None))
    } else if live && ctx.exchange().is_none() {
        Some(("no_api_wallet", None))
    } else {
        None
    };

    let claimed = ctx
        .book
        .claim_signal(NewSignal {
            task_id: task.id,
            address: address.clone(),
            tid: fill.tid,
            coin: fill.coin.clone(),
            kind: signal.kind,
            px: fill.px,
            sz: fill.sz,
            time_ms: fill.time_ms,
        })
        .await
        .map_err(|error| error.to_string())?;
    let Some(signal_id) = claimed else {
        return Ok(None);
    };

    let (outcome, detail) = match early {
        Some((outcome, detail)) => (outcome.to_owned(), detail.map(str::to_owned)),
        None => match trade(ctx, &task, &signal, &address).await {
            Ok(result) => result,
            Err(error) => {
                let error = redact(&error);
                finish(ctx, signal_id, "failed", Some(&error)).await;
                return Err(error);
            }
        },
    };
    finish(ctx, signal_id, &outcome, detail.as_deref()).await;
    Ok(Some(outcome))
}

/// Decide what the fill means for the task and have it carried out.
async fn trade(
    ctx: &Engine,
    task: &PerpsTask,
    signal: &SourceSignal,
    address: &str,
) -> Result<(String, Option<String>), String> {
    let mut now = now_ms();
    let coin = &signal.fill.coin;
    let live = task.mode == TradingMode::Live;
    let market = ctx.state.market(coin);
    let mid = ctx
        .state
        .mid(coin)
        .filter(|price| price.is_finite() && *price > 0.0);
    let our_position = ctx
        .book
        .position_for_coin(coin, task.mode)
        .await
        .map_err(|error| error.to_string())?;

    // The technical switch guards openings only; a close is always allowed.
    let opens = matches!(signal.kind, SignalKind::Open | SignalKind::Flip);
    let guard = if live {
        Guards::can_open
    } else {
        Guards::can_open_without_account
    };
    let mut open_blocked = if opens {
        guard(&ctx.guards, now, &ctx.state, address).err()
    } else {
        None
    };
    let account_position = if live {
        ctx.state.account_position(coin)
    } else {
        None
    };
    let foreign_position = live && account_position.is_some() && our_position.is_none();

    // The last poll may have run before the source opened: fetch its state once more.
    if opens
        && open_blocked.is_none()
        && !foreign_position
        && task.watches(coin)
        && market.is_some()
        && mid.is_some()
        && now - signal.fill.time_ms <= ctx.limits.max_signal_age_ms
        && ctx.state.source_position(address, coin).is_none()
    {
        ctx.refresh_source(address).await;
        now = now_ms();
        open_blocked = guard(&ctx.guards, now, &ctx.state, address).err();
    }

    let (our_leverage, free_margin) = if live {
        (
            account_position
                .as_ref()
                .map(|position| (position.cross, position.leverage)),
            ctx.state.account().map(|account| account.withdrawable),
        )
    } else {
        (None, Some(ctx.limits.total_margin_usdc))
    };
    let total_margin_used: f64 = ctx
        .book
        .open_positions(Some(task.mode))
        .await
        .map_err(|error| error.to_string())?
        .iter()
        .map(|position| position.margin_usdc)
        .sum();

    let input = MirrorInput {
        task,
        signal,
        source_leverage: ctx.state.source_leverage(address, coin),
        market: market.as_ref(),
        mid,
        our_position: our_position.as_ref(),
        our_leverage,
        free_margin,
        total_margin_used,
        foreign_position,
        open_blocked,
        limits: &ctx.limits,
        now_ms: now,
    };
    let decision = match decide(&input) {
        Ok(decision) => decision,
        Err(reason) => return Ok(("skipped".to_owned(), Some(reason.as_str().to_owned()))),
    };

    let report = if live {
        let Some(exchange) = ctx.trading_exchange() else {
            return Ok(("no_api_wallet".to_owned(), None));
        };
        executor::run_steps(
            exchange.as_ref(),
            &ctx.book,
            &ctx.state,
            task,
            signal,
            &decision.steps,
            ctx.close_delay,
        )
        .await
    } else {
        paper::run_paper(&ctx.book, &ctx.state, task, signal, &decision.steps, now_ms()).await
    };
    if report.steps_done > 0 {
        ctx.telemetry.record(now_ms() - signal.fill.time_ms);
    }
    Ok(outcome_of(&report, decision.open_skipped))
}

/// What a run did, as the outcome of the signal.
fn outcome_of(report: &ExecutionReport, open_skipped: Option<SkipReason>) -> (String, Option<String>) {
    if report.pending_close {
        return (
            "pending_close".to_owned(),
            report.error.as_deref().map(redact),
        );
    }
    if let Some(error) = &report.error {
        return ("failed".to_owned(), Some(redact(error)));
    }
    if report.opened.is_some() {
        return ("opened".to_owned(), None);
    }
    if report.closed.is_some() {
        let detail = open_skipped.map(|reason| format!("open_skipped:{}", reason.as_str()));
        return ("closed".to_owned(), detail);
    }
    ("done".to_owned(), None)
}

/// Write the outcome of a signal into the book.
async fn finish(ctx: &Engine, signal_id: i64, outcome: &str, detail: Option<&str>) {
    if let Err(error) = ctx.book.finish_signal(signal_id, outcome, detail).await {
        logger::warning(
            LogTag::Perps,
            &format!("a perps signal could not be finished: {error}"),
        );
    }
}

/// Compare open positions with the exchange and with their sources, and try again what
/// is waiting to be closed.
pub(crate) async fn reconcile_once(ctx: &Engine) {
    ctx.reload_exchange().await;
    let _trading = ctx.trading.lock().await;
    let now = now_ms();

    let open = match ctx.book.open_positions(None).await {
        Ok(open) => open,
        Err(error) => {
            logger::warning(
                LogTag::Perps,
                &format!("the open perps positions could not be read: {error}"),
            );
            return;
        }
    };

    if open
        .iter()
        .any(|position| position.mode == TradingMode::Live)
    {
        let address = ctx.settings.trading_address().to_owned();
        if !address.is_empty() {
            match tokio::time::timeout(POLL_TIMEOUT, ctx.info.own_account(&address)).await {
                Ok(Ok(account)) => {
                    ctx.state.set_account(account.clone());
                    match reconcile_positions(&ctx.book, &account, now).await {
                        Ok(messages) => {
                            for message in messages {
                                logger::info(LogTag::Perps, &redact(&message));
                            }
                        }
                        Err(error) => logger::warning(
                            LogTag::Perps,
                            &format!(
                                "the positions could not be compared with the exchange: {}",
                                redact(&error)
                            ),
                        ),
                    }
                }
                Ok(Err(error)) => logger::warning(
                    LogTag::Perps,
                    &format!(
                        "the own account could not be fetched: {}",
                        redact(&error)
                    ),
                ),
                Err(_) => logger::warning(
                    LogTag::Perps,
                    "the own account took too long to answer",
                ),
            }
        }
    }

    let open = match ctx.book.open_positions(None).await {
        Ok(open) => open,
        Err(error) => {
            logger::warning(
                LogTag::Perps,
                &format!("the open perps positions could not be read: {error}"),
            );
            return;
        }
    };
    for position in open
        .iter()
        .filter(|position| position.status == PositionStatus::Closing)
    {
        if let Err(error) = ctx
            .close_locked(position, executor::SOURCE_CLOSE, 0)
            .await
        {
            logger::warning(
                LogTag::Perps,
                &format!(
                    "the pending close of {} could not be sent: {}",
                    position.coin,
                    redact(&error)
                ),
            );
        }
    }

    let closed = close_orphans(
        &ctx.book,
        &ctx.state,
        now,
        |coin| ctx.state.mid(coin),
        |position, _price| async move {
            ctx.close_locked(&position, SOURCE_FLAT, CLOSE_RETRIES)
                .await
                .map(|_| ())
        },
    )
    .await;
    match closed {
        Ok(0) => {}
        Ok(count) => logger::info(
            LogTag::Perps,
            &format!("{count} perps position(s) closed: the source no longer holds the market"),
        ),
        Err(error) => logger::warning(
            LogTag::Perps,
            &format!(
                "the positions could not be compared with their sources: {}",
                redact(&error)
            ),
        ),
    }
}

/// Why the loop stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    Shutdown,
    NoWork,
    StreamClosed,
}

/// Follow the stream, poll the states and reconcile, until there is nothing left to do.
pub(crate) async fn run_loop(
    ctx: Arc<Engine>,
    mut events: mpsc::Receiver<StreamEvent>,
    users: watch::Sender<Vec<String>>,
    shutdown: Arc<Notify>,
) -> Stop {
    if !has_work(&ctx).await {
        return Stop::NoWork;
    }

    let notified = shutdown.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();

    let started = Instant::now();
    let mut poll = PollState::default();
    tokio::select! {
        _ = &mut notified => return Stop::Shutdown,
        _ = poll_once(&ctx, &mut poll, &users) => {}
    }
    reconcile_once(&ctx).await;
    if !has_work(&ctx).await {
        return Stop::NoWork;
    }

    let mut poll_tick = interval_at(started + POLL_INTERVAL, POLL_INTERVAL);
    poll_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut reconcile_tick = interval_at(started + RECONCILE_INTERVAL, RECONCILE_INTERVAL);
    reconcile_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            _ = &mut notified => return Stop::Shutdown,
            event = events.recv() => match event {
                Some(event) => handle_event(&ctx, event).await,
                None => return Stop::StreamClosed,
            },
            _ = poll_tick.tick() => {
                poll_once(&ctx, &mut poll, &users).await;
                if !has_work(&ctx).await {
                    return Stop::NoWork;
                }
            }
            _ = reconcile_tick.tick() => reconcile_once(&ctx).await,
        }
    }
}

async fn handle_event(ctx: &Engine, event: StreamEvent) {
    match event {
        StreamEvent::Connected => {
            ctx.guards.record_connected();
            logger::info(LogTag::Perps, "the fill stream is connected");
        }
        StreamEvent::Disconnected(reason) => {
            ctx.guards.record_disconnected();
            logger::warning(
                LogTag::Perps,
                &format!("the fill stream is disconnected: {}", redact(&reason)),
            );
        }
        StreamEvent::Mids(prices) => {
            let now = now_ms();
            ctx.state.set_mids(prices, now);
            ctx.guards.record_stream_message(now);
        }
        StreamEvent::Fill(fill) => {
            ctx.guards.record_stream_message(now_ms());
            handle_fill(ctx, fill).await;
        }
        StreamEvent::Snapshot { address: _, fills } => {
            ctx.guards.record_stream_message(now_ms());
            for fill in fills {
                handle_fill(ctx, fill).await;
            }
        }
    }
}

async fn handle_fill(ctx: &Engine, fill: SourceFill) {
    let coin = fill.coin.clone();
    match process_fill(ctx, fill).await {
        Ok(Some(outcome)) => logger::info(LogTag::Perps, &format!("{coin}: {outcome}")),
        Ok(None) => {}
        Err(error) => logger::warning(LogTag::Perps, &format!("{coin}: {error}")),
    }
}

/// Whether there is anything to do: an enabled task or a position that is still open.
async fn has_work(ctx: &Engine) -> bool {
    let tasks = match ctx.book.list_tasks().await {
        Ok(tasks) => tasks,
        Err(error) => {
            logger::warning(
                LogTag::Perps,
                &format!("the perps tasks could not be read: {error}"),
            );
            return false;
        }
    };
    if tasks.iter().any(|task| task.enabled) {
        return true;
    }
    match ctx.book.open_positions(None).await {
        Ok(positions) => !positions.is_empty(),
        Err(error) => {
            logger::warning(
                LogTag::Perps,
                &format!("the open perps positions could not be read: {error}"),
            );
            false
        }
    }
}

/// What the poll keeps between two runs.
#[derive(Debug, Default)]
struct PollState {
    tick: u64,
    last_warning_ms: i64,
}

/// Fetch what the copy needs to know: markets, watched wallets, prices and states.
async fn poll_once(ctx: &Engine, poll: &mut PollState, users: &watch::Sender<Vec<String>>) {
    let now = now_ms();
    let tick = poll.tick;
    poll.tick = tick.wrapping_add(1);

    let tasks = match ctx.book.list_tasks().await {
        Ok(tasks) => tasks,
        Err(error) => {
            warn_throttled(
                poll,
                now,
                &format!("the perps tasks could not be read: {error}"),
            );
            return;
        }
    };
    let masters: Vec<String> = tasks
        .iter()
        .filter(|task| task.enabled)
        .map(|task| task.address.trim().to_ascii_lowercase())
        .filter(|address| !address.is_empty())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();

    if tick % MARKETS_EVERY == 0 {
        match tokio::time::timeout(POLL_TIMEOUT, ctx.info.markets()).await {
            Ok(Ok(markets)) => ctx.state.set_markets(markets),
            Ok(Err(error)) => warn_throttled(
                poll,
                now,
                &format!("the market list could not be fetched: {}", redact(&error)),
            ),
            Err(_) => warn_throttled(poll, now, "the market list took too long to answer"),
        }
    }

    if tick % SUB_ACCOUNTS_EVERY == 0 {
        for master in &masters {
            match tokio::time::timeout(POLL_TIMEOUT, ctx.info.sub_accounts(master)).await {
                Ok(Ok(subs)) => ctx.learn_sub_accounts(master, subs),
                Ok(Err(error)) => warn_throttled(
                    poll,
                    now,
                    &format!(
                        "the sub-accounts of a source could not be fetched: {}",
                        redact(&error)
                    ),
                ),
                Err(_) => warn_throttled(
                    poll,
                    now,
                    "the sub-accounts of a source took too long to answer",
                ),
            }
        }
    }

    let mut watched: Vec<String> = masters.clone();
    for master in &masters {
        watched.extend(ctx.sub_accounts_of(master));
    }
    watched.sort();
    watched.dedup();
    let _ = users.send_if_modified(|current| {
        if *current == watched {
            return false;
        }
        *current = watched.clone();
        true
    });

    let address = ctx.settings.trading_address().to_owned();
    if !address.is_empty() {
        match tokio::time::timeout(POLL_TIMEOUT, ctx.info.own_account(&address)).await {
            Ok(Ok(account)) => ctx.state.set_account(account),
            Ok(Err(error)) => warn_throttled(
                poll,
                now,
                &format!("the own account could not be fetched: {}", redact(&error)),
            ),
            Err(_) => warn_throttled(poll, now, "the own account took too long to answer"),
        }
    }

    if tick % MIDS_EVERY == 0 && now - ctx.state.mids_at_ms() >= MIDS_MAX_AGE_MS {
        match tokio::time::timeout(POLL_TIMEOUT, ctx.info.mids()).await {
            Ok(Ok(prices)) => ctx.state.set_mids(prices, now_ms()),
            Ok(Err(error)) => warn_throttled(
                poll,
                now,
                &format!("the prices could not be fetched: {}", redact(&error)),
            ),
            Err(_) => warn_throttled(poll, now, "the prices took too long to answer"),
        }
    }

    let fetched = futures::future::join_all(watched.iter().map(|address| {
        let info = Arc::clone(&ctx.info);
        async move {
            let answer = tokio::time::timeout(POLL_TIMEOUT, info.account(address)).await;
            (address.clone(), answer)
        }
    }))
    .await;
    for (address, answer) in fetched {
        match answer {
            Ok(Ok(state)) => ctx.state.set_source(&address, state),
            Ok(Err(error)) => warn_throttled(
                poll,
                now,
                &format!(
                    "the state of a source could not be fetched: {}",
                    redact(&error)
                ),
            ),
            Err(_) => warn_throttled(poll, now, "the state of a source took too long to answer"),
        }
    }
}

/// Write a warning at most once a minute, so a broken connection does not fill the log.
fn warn_throttled(poll: &mut PollState, now_ms: i64, message: &str) {
    if now_ms - poll.last_warning_ms < WARNING_PAUSE_MS {
        return;
    }
    poll.last_warning_ms = now_ms;
    logger::warning(LogTag::Perps, message);
}

/// The exchange for the API wallet in the book, if there is one that fits the settings.
pub(crate) async fn build_exchange(
    book: &PerpsBook,
    settings: &Settings,
) -> Option<Arc<dyn Exchange>> {
    match book.load_agent().await {
        Ok(Some(agent)) => exchange_from_agent(&agent, settings),
        Ok(None) => None,
        Err(error) => {
            logger::warning(
                LogTag::Perps,
                &format!("the stored API wallet could not be read: {error}"),
            );
            None
        }
    }
}

/// The exchange for a stored API wallet: the key must decrypt and belong to the stored
/// address. The key itself is never written anywhere.
fn exchange_from_agent(agent: &StoredAgent, settings: &Settings) -> Option<Arc<dyn Exchange>> {
    let encrypted = EncryptedData {
        ciphertext: agent.ciphertext.clone(),
        nonce: agent.nonce.clone(),
    };
    let secret = match decrypt_private_key(&encrypted) {
        Ok(secret) => secret,
        Err(_) => {
            logger::warning(
                LogTag::Perps,
                "the stored API wallet could not be decrypted",
            );
            return None;
        }
    };
    let signer = match AgentSigner::from_hex(&secret) {
        Ok(signer) => signer,
        Err(_) => {
            logger::warning(LogTag::Perps, "the stored API wallet is not a valid key");
            return None;
        }
    };
    if !signer.address_hex().eq_ignore_ascii_case(agent.address.trim()) {
        logger::warning(
            LogTag::Perps,
            "the stored API wallet does not belong to the stored address",
        );
        return None;
    }
    Some(Arc::new(LiveExecutor::new(
        HyperliquidApi::new(settings.network),
        signer,
        settings.vault_bytes(),
    )))
}

static ENGINE: OnceLock<RwLock<Option<Arc<Engine>>>> = OnceLock::new();

fn engine_slot() -> &'static RwLock<Option<Arc<Engine>>> {
    ENGINE.get_or_init(|| RwLock::new(None))
}

/// The running engine, if the perps service is at work.
pub fn engine() -> Option<Arc<Engine>> {
    lock_read(engine_slot()).clone()
}

pub(crate) fn publish_engine(ctx: &Arc<Engine>) {
    *lock_write(engine_slot()) = Some(Arc::clone(ctx));
}

pub(crate) fn withdraw_engine() {
    *lock_write(engine_slot()) = None;
}

/// The positions book of the perps module.
pub fn open_book() -> Result<PerpsBook, String> {
    PerpsBook::open(&crate::paths::perps_db_path()).map_err(|error| error.to_string())
}

/// The limits of the mirror from the configuration.
pub(crate) fn limits_from_config(config: &PerpsConfig) -> Limits {
    Limits {
        max_leverage: config.max_leverage,
        total_margin_usdc: config.total_margin_usdc,
        max_signal_age_ms: config.max_signal_age_ms,
        min_order_notional_usdc: Limits::default().min_order_notional_usdc,
    }
}

/// The perps copy service.
pub struct PerpsService;

#[async_trait]
impl Service for PerpsService {
    fn name(&self) -> &'static str {
        "perps"
    }

    fn priority(&self) -> i32 {
        160
    }

    fn dependencies(&self) -> Vec<&'static str> {
        Vec::new()
    }

    fn is_enabled(&self) -> bool {
        crate::global::is_initialization_complete() && get_config_clone().perps.enabled
    }

    async fn start(
        &mut self,
        shutdown: Arc<Notify>,
        _monitor: tokio_metrics::TaskMonitor,
    ) -> crate::Result<Vec<JoinHandle<()>>> {
        Ok(vec![tokio::spawn(supervise(shutdown))])
    }

    async fn stop(&mut self) -> crate::Result<()> {
        withdraw_engine();
        Ok(())
    }

    async fn health(&self) -> ServiceHealth {
        ServiceHealth::Healthy
    }

    async fn metrics(&self) -> ServiceMetrics {
        ServiceMetrics::default()
    }
}

/// Keep the copy running: after a stop without shutdown, wait and look for work again.
async fn supervise(shutdown: Arc<Notify>) {
    loop {
        match run(&shutdown).await {
            Stop::Shutdown => return,
            Stop::NoWork => logger::debug(LogTag::Perps, "no perps task is enabled"),
            Stop::StreamClosed => logger::warning(LogTag::Perps, "the fill stream ended"),
        }
        let notified = shutdown.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        tokio::select! {
            _ = &mut notified => return,
            _ = tokio::time::sleep(IDLE_WAIT) => {}
        }
    }
}

/// One run of the copy: load everything, follow the stream, stop on shutdown.
async fn run(shutdown: &Arc<Notify>) -> Stop {
    let config = get_config_clone().perps;
    let book = match open_book() {
        Ok(book) => book,
        Err(error) => {
            logger::error(
                LogTag::Perps,
                &format!("the perps book could not be opened: {error}"),
            );
            return Stop::NoWork;
        }
    };
    let settings = Settings::from_config(&config);
    let info: Arc<dyn InfoSource> = Arc::new(HyperliquidApi::new(settings.network));
    let ctx = Arc::new(Engine::new(book, info, settings, limits_from_config(&config)));
    ctx.reload_exchange().await;
    if !has_work(&ctx).await {
        return Stop::NoWork;
    }

    publish_engine(&ctx);
    let (events_tx, events_rx) = mpsc::channel(STREAM_BUFFER);
    let (users_tx, users_rx) = watch::channel(Vec::new());
    let stream = tokio::spawn(stream::run(
        StreamConfig::new(ctx.settings.network.ws_url()),
        users_rx,
        events_tx,
        Arc::clone(shutdown),
    ));
    let stop = run_loop(Arc::clone(&ctx), events_rx, users_tx, Arc::clone(shutdown)).await;
    stream.abort();
    withdraw_engine();
    stop
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, VecDeque};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use tokio::sync::{mpsc, watch, Notify};

    use crate::config::PerpsConfig;
    use crate::perps::actions::OrderOutcome;
    use crate::perps::api::{HyperliquidApi, Network};
    use crate::perps::book::{NewTask, PerpsBook};
    use crate::perps::executor::{Exchange, OrderRequest};
    use crate::perps::info::{AccountState, ExchangePosition, MarketInfo};
    use crate::perps::mirror::Limits;
    use crate::perps::signer::AgentSigner;
    use crate::perps::stream::StreamEvent;
    use crate::perps::types::{
        OrderSide, PerpsPosition, PerpsTask, PositionSide, PositionStatus, SignalKind, SourceFill,
    };
    use crate::secure_storage::encrypt_private_key;
    use crate::services::Service;
    use crate::trader::paper::TradingMode;

    use super::{
        build_exchange, limits_from_config, poll_once, process_fill, reconcile_once, run_loop,
        Engine, InfoSource, PerpsService, PollState, Settings, Stop,
    };

    const SOURCE: &str = "0x1111111111111111111111111111111111111111";
    const SUB: &str = "0x2222222222222222222222222222222222222222";
    const ACCOUNT: &str = "0x3333333333333333333333333333333333333333";
    const OTHER: &str = "0x4444444444444444444444444444444444444444";
    const MID: f64 = 60_000.0;

    /// The info endpoint as a set of answers the tests put in place.
    #[derive(Default)]
    struct FakeInfo {
        markets: Mutex<Vec<MarketInfo>>,
        accounts: Mutex<HashMap<String, AccountState>>,
        own: Mutex<Option<AccountState>>,
        mids: Mutex<HashMap<String, f64>>,
        subs: Mutex<HashMap<String, Vec<String>>>,
        calls: Mutex<Vec<String>>,
    }

    impl FakeInfo {
        fn set_account(&self, user: &str, state: AccountState) {
            self.accounts
                .lock()
                .unwrap()
                .insert(user.to_ascii_lowercase(), state);
        }

        /// What `own_account` answers, whatever the perps state of the account says.
        fn set_own(&self, state: AccountState) {
            *self.own.lock().unwrap() = Some(state);
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl InfoSource for FakeInfo {
        async fn markets(&self) -> Result<Vec<MarketInfo>, String> {
            self.calls.lock().unwrap().push("markets".to_string());
            Ok(self.markets.lock().unwrap().clone())
        }

        async fn account(&self, user: &str) -> Result<AccountState, String> {
            let key = user.to_ascii_lowercase();
            self.calls.lock().unwrap().push(format!("account:{key}"));
            self.accounts
                .lock()
                .unwrap()
                .get(&key)
                .cloned()
                .ok_or_else(|| format!("no state for {key}"))
        }

        async fn mids(&self) -> Result<HashMap<String, f64>, String> {
            self.calls.lock().unwrap().push("mids".to_string());
            Ok(self.mids.lock().unwrap().clone())
        }

        async fn sub_accounts(&self, user: &str) -> Result<Vec<String>, String> {
            let key = user.to_ascii_lowercase();
            self.calls
                .lock()
                .unwrap()
                .push(format!("sub_accounts:{key}"));
            Ok(self.subs.lock().unwrap().get(&key).cloned().unwrap_or_default())
        }

        async fn own_account(&self, user: &str) -> Result<AccountState, String> {
            let key = user.to_ascii_lowercase();
            self.calls
                .lock()
                .unwrap()
                .push(format!("own_account:{key}"));
            let own = self.own.lock().unwrap().clone();
            match own {
                Some(state) => Ok(state),
                None => self.account(user).await,
            }
        }
    }

    /// The exchange as a list of answers; an order beyond the list fills at once.
    struct FakeExchange {
        answers: Mutex<VecDeque<Result<OrderOutcome, String>>>,
        orders: Mutex<Vec<OrderRequest>>,
        leverage: Mutex<Vec<(u32, u32)>>,
    }

    impl FakeExchange {
        fn filling() -> Arc<Self> {
            Self::with_answers(Vec::new())
        }

        fn rejecting() -> Arc<Self> {
            let rejection = Ok(OrderOutcome::Rejected("Insufficient margin".to_string()));
            Self::with_answers(vec![rejection; 16])
        }

        fn with_answers(answers: Vec<Result<OrderOutcome, String>>) -> Arc<Self> {
            Arc::new(FakeExchange {
                answers: Mutex::new(answers.into()),
                orders: Mutex::new(Vec::new()),
                leverage: Mutex::new(Vec::new()),
            })
        }

        fn orders(&self) -> Vec<OrderRequest> {
            self.orders.lock().unwrap().clone()
        }

        fn leverage_calls(&self) -> Vec<(u32, u32)> {
            self.leverage.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Exchange for FakeExchange {
        async fn set_leverage(&self, asset: u32, leverage: u32) -> Result<(), String> {
            self.leverage.lock().unwrap().push((asset, leverage));
            Ok(())
        }

        async fn place_order(&self, order: &OrderRequest) -> Result<OrderOutcome, String> {
            self.orders.lock().unwrap().push(order.clone());
            let queued = self.answers.lock().unwrap().pop_front();
            match queued {
                Some(answer) => answer,
                None => Ok(OrderOutcome::Filled {
                    total_sz: order.size,
                    avg_px: order.price,
                    oid: 7,
                }),
            }
        }
    }

    struct World {
        _directory: tempfile::TempDir,
        ctx: Engine,
        info: Arc<FakeInfo>,
    }

    fn settings() -> Settings {
        Settings {
            network: Network::Mainnet,
            account_address: ACCOUNT.to_string(),
            vault_address: String::new(),
        }
    }

    fn market(coin: &str, asset: u32, sz_decimals: u8, max_leverage: u32) -> MarketInfo {
        MarketInfo {
            coin: coin.to_string(),
            asset,
            sz_decimals,
            max_leverage,
        }
    }

    fn exchange_position(coin: &str, szi: f64, leverage: u32) -> ExchangePosition {
        ExchangePosition {
            coin: coin.to_string(),
            szi,
            entry_px: MID,
            cross: false,
            leverage,
            liquidation_px: None,
            margin_used: 50.0,
            position_value: szi.abs() * MID,
            unrealized_pnl: 0.0,
        }
    }

    fn account_at(positions: Vec<ExchangePosition>, fetched_at_ms: i64) -> AccountState {
        AccountState {
            positions,
            account_value: 5_000.0,
            total_margin_used: 0.0,
            withdrawable: 5_000.0,
            fetched_at_ms,
            spot_collateral: false,
        }
    }

    fn account(positions: Vec<ExchangePosition>) -> AccountState {
        account_at(positions, super::super::now_ms())
    }

    /// The own account as a unified account: a small spot balance backs its positions.
    fn unified(positions: Vec<ExchangePosition>) -> AccountState {
        AccountState {
            account_value: 26.0,
            total_margin_used: 0.0,
            withdrawable: 26.0,
            spot_collateral: true,
            ..account(positions)
        }
    }

    fn fill_at(
        address: &str,
        tid: u64,
        coin: &str,
        side: OrderSide,
        sz: f64,
        start_position: f64,
    ) -> SourceFill {
        SourceFill {
            address: address.to_string(),
            tid,
            oid: 1_000 + tid,
            coin: coin.to_string(),
            side,
            px: MID,
            sz,
            start_position,
            time_ms: super::super::now_ms(),
            dir: String::new(),
            hash: "0xabc".to_string(),
            liquidation: false,
        }
    }

    fn open_fill(tid: u64) -> SourceFill {
        fill_at(SOURCE, tid, "BTC", OrderSide::Buy, 0.5, 0.0)
    }

    fn close_fill(tid: u64) -> SourceFill {
        fill_at(SOURCE, tid, "BTC", OrderSide::Sell, 0.5, 0.5)
    }

    fn flip_fill(tid: u64) -> SourceFill {
        fill_at(SOURCE, tid, "BTC", OrderSide::Sell, 1.0, 0.5)
    }

    /// A book with one task for `SOURCE`, a fake info endpoint and a state that
    /// knows the markets, the prices, the source and the account.
    async fn build(
        mode: TradingMode,
        settings: Settings,
        connected: bool,
        exchange: Option<Arc<dyn Exchange>>,
    ) -> World {
        let directory = tempfile::tempdir().unwrap();
        let book = PerpsBook::open(&directory.path().join("perps.db")).unwrap();
        book.insert_task(NewTask {
            name: "top trader".to_string(),
            address: SOURCE.to_string(),
            coins: vec!["BTC".to_string(), "ETH".to_string(), "SOL".to_string()],
            enabled: true,
            mode,
            margin_per_trade_usdc: 50.0,
            max_leverage: 20,
            min_source_notional_usdc: 100.0,
            slippage_pct: 0.003,
            close_slippage_pct: 0.01,
        })
        .await
        .unwrap();

        let info = Arc::new(FakeInfo::default());
        let source = account(vec![exchange_position("BTC", 0.5, 10)]);
        info.markets.lock().unwrap().extend([
            market("BTC", 0, 5, 40),
            market("ETH", 1, 4, 25),
            market("SOL", 5, 2, 20),
        ]);
        info.mids.lock().unwrap().extend([
            ("BTC".to_string(), MID),
            ("ETH".to_string(), 3_000.0),
            ("SOL".to_string(), 60.0),
        ]);
        info.set_account(SOURCE, source.clone());
        info.set_account(ACCOUNT, account(Vec::new()));

        let mut ctx = Engine::new(book, info.clone(), settings, Limits::default())
            .with_close_delay(Duration::ZERO);
        if let Some(exchange) = exchange {
            ctx = ctx.with_exchange(exchange);
        }
        ctx.state().set_markets(info.markets.lock().unwrap().clone());
        ctx.state()
            .set_mids(info.mids.lock().unwrap().clone(), super::super::now_ms());
        ctx.state().set_source(SOURCE, source);
        ctx.state().set_account(account(Vec::new()));
        if connected {
            ctx.guards().record_connected();
            ctx.guards().record_stream_message(super::super::now_ms());
        }
        World {
            _directory: directory,
            ctx,
            info,
        }
    }

    async fn world(mode: TradingMode) -> World {
        build(mode, settings(), true, None).await
    }

    async fn task(ctx: &Engine) -> PerpsTask {
        ctx.book()
            .list_tasks()
            .await
            .unwrap()
            .remove(0)
    }

    async fn open_position(ctx: &Engine, mode: TradingMode) -> PerpsPosition {
        ctx.book()
            .position_for_coin("BTC", mode)
            .await
            .unwrap()
            .expect("an open position")
    }

    async fn wait_until(condition: impl Fn() -> bool) {
        for _ in 0..500 {
            if condition() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the condition was not met in time");
    }

    async fn wait_for_position(ctx: &Engine, mode: TradingMode) -> Option<PerpsPosition> {
        for _ in 0..500 {
            if let Some(position) = ctx.book().position_for_coin("BTC", mode).await.unwrap() {
                return Some(position);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        None
    }

    #[tokio::test]
    async fn a_paper_task_opens_a_position_and_writes_a_signal() {
        let world = world(TradingMode::Paper).await;
        let outcome = process_fill(&world.ctx, open_fill(1)).await.unwrap();
        assert_eq!(outcome.as_deref(), Some("opened"));

        let position = open_position(&world.ctx, TradingMode::Paper).await;
        assert_eq!(position.side, PositionSide::Long);
        assert!((position.size - 0.00833).abs() < 1e-12, "size {}", position.size);
        assert_eq!(position.leverage, 10);
        assert!((position.margin_usdc - 49.98).abs() < 1e-6);
        assert_eq!(position.status, PositionStatus::Open);
        assert_eq!(position.mode, TradingMode::Paper);
        assert_eq!(position.source_tid, 1);

        let signals = world.ctx.book().signals(10).await.unwrap();
        assert_eq!(signals.len(), 1);
        assert_eq!(signals[0].kind, SignalKind::Open);
        assert_eq!(signals[0].address, SOURCE);
        assert_eq!(signals[0].tid, 1);
        assert_eq!(signals[0].outcome.as_deref(), Some("opened"));
    }

    #[tokio::test]
    async fn the_same_fill_a_second_time_does_nothing() {
        let world = world(TradingMode::Paper).await;
        let first = process_fill(&world.ctx, open_fill(1)).await.unwrap();
        assert_eq!(first.as_deref(), Some("opened"));
        let second = process_fill(&world.ctx, open_fill(1)).await.unwrap();
        assert_eq!(second, None);

        assert_eq!(world.ctx.book().open_positions(None).await.unwrap().len(), 1);
        assert_eq!(world.ctx.book().signals(10).await.unwrap().len(), 1);
        assert_eq!(world.ctx.book().fills(10).await.unwrap().len(), 1);
        assert!(
            world.info.calls().is_empty(),
            "a fill that is known already costs no request"
        );
    }

    #[tokio::test]
    async fn a_live_task_without_an_api_wallet_does_not_trade() {
        let world = world(TradingMode::Live).await;
        let outcome = process_fill(&world.ctx, open_fill(1)).await.unwrap();
        assert_eq!(outcome.as_deref(), Some("no_api_wallet"));

        assert!(world.ctx.book().open_positions(None).await.unwrap().is_empty());
        let signals = world.ctx.book().signals(10).await.unwrap();
        assert_eq!(signals[0].outcome.as_deref(), Some("no_api_wallet"));
    }

    #[tokio::test]
    async fn a_live_task_without_an_account_address_does_not_trade() {
        let settings = Settings {
            account_address: String::new(),
            ..settings()
        };
        let world = build(TradingMode::Live, settings, true, None).await;
        let outcome = process_fill(&world.ctx, open_fill(1)).await.unwrap();
        assert_eq!(outcome.as_deref(), Some("no_account"));

        assert!(world.ctx.book().open_positions(None).await.unwrap().is_empty());
        let signals = world.ctx.book().signals(10).await.unwrap();
        assert_eq!(signals[0].outcome.as_deref(), Some("no_account"));
    }

    #[tokio::test]
    async fn a_disabled_task_is_ignored() {
        let world = world(TradingMode::Paper).await;
        let mut task = task(&world.ctx).await;
        task.enabled = false;
        assert!(world.ctx.book().update_task(task).await.unwrap());

        assert_eq!(process_fill(&world.ctx, open_fill(1)).await.unwrap(), None);
        assert!(world.ctx.book().signals(10).await.unwrap().is_empty());
        assert!(world.ctx.book().open_positions(None).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_fill_of_an_unknown_wallet_is_ignored() {
        let world = world(TradingMode::Paper).await;
        let fill = fill_at(OTHER, 1, "BTC", OrderSide::Buy, 0.5, 0.0);
        assert_eq!(process_fill(&world.ctx, fill).await.unwrap(), None);
        assert!(world.ctx.book().signals(10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_market_the_task_does_not_watch_is_skipped() {
        let world = world(TradingMode::Paper).await;
        let mut task = task(&world.ctx).await;
        task.coins = vec!["BTC".to_string()];
        world.ctx.book().update_task(task).await.unwrap();

        let fill = fill_at(SOURCE, 1, "SOL", OrderSide::Buy, 10.0, 0.0);
        let outcome = process_fill(&world.ctx, fill).await.unwrap();
        assert_eq!(outcome.as_deref(), Some("skipped"));

        let signals = world.ctx.book().signals(10).await.unwrap();
        assert_eq!(signals.len(), 1);
        assert_eq!(signals[0].outcome.as_deref(), Some("skipped"));
        assert_eq!(signals[0].detail.as_deref(), Some("not_watched"));
        assert!(world.ctx.book().open_positions(None).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_leverage_of_the_source_is_capped_at_twenty() {
        let world = world(TradingMode::Paper).await;
        let source = account(vec![exchange_position("BTC", 0.5, 40)]);
        world.info.set_account(SOURCE, source.clone());
        world.ctx.state().set_source(SOURCE, source);

        let outcome = process_fill(&world.ctx, open_fill(1)).await.unwrap();
        assert_eq!(outcome.as_deref(), Some("opened"));

        let position = open_position(&world.ctx, TradingMode::Paper).await;
        assert_eq!(position.leverage, 20);
        assert!((position.size - 0.01666).abs() < 1e-12, "size {}", position.size);
    }

    #[tokio::test]
    async fn the_leverage_never_exceeds_the_limit_of_the_task() {
        let world = world(TradingMode::Paper).await;
        let mut task = task(&world.ctx).await;
        task.max_leverage = 5;
        world.ctx.book().update_task(task).await.unwrap();
        let source = account(vec![exchange_position("BTC", 0.5, 40)]);
        world.info.set_account(SOURCE, source.clone());
        world.ctx.state().set_source(SOURCE, source);

        process_fill(&world.ctx, open_fill(1)).await.unwrap();

        let position = open_position(&world.ctx, TradingMode::Paper).await;
        assert_eq!(position.leverage, 5);
        assert!((position.size - 0.00416).abs() < 1e-12, "size {}", position.size);
    }

    #[tokio::test]
    async fn the_state_of_the_source_is_fetched_when_the_poll_has_not_seen_the_open_yet() {
        let world = world(TradingMode::Paper).await;
        // The last poll still saw the source without a position.
        world.ctx.state().set_source(SOURCE, account(Vec::new()));
        world
            .info
            .set_account(SOURCE, account(vec![exchange_position("BTC", 0.5, 7)]));

        let outcome = process_fill(&world.ctx, open_fill(1)).await.unwrap();
        assert_eq!(outcome.as_deref(), Some("opened"));

        let position = open_position(&world.ctx, TradingMode::Paper).await;
        assert_eq!(position.leverage, 7);
        assert!(world.info.calls().contains(&format!("account:{SOURCE}")));
    }

    #[tokio::test]
    async fn a_fill_of_a_sub_account_is_copied() {
        let world = world(TradingMode::Paper).await;
        world.ctx.learn_sub_accounts(SOURCE, vec![SUB.to_string()]);
        let sub = account(vec![exchange_position("BTC", 0.5, 8)]);
        world.info.set_account(SUB, sub.clone());
        world.ctx.state().set_source(SUB, sub);

        let fill = fill_at(SUB, 1, "BTC", OrderSide::Buy, 0.5, 0.0);
        let outcome = process_fill(&world.ctx, fill).await.unwrap();
        assert_eq!(outcome.as_deref(), Some("opened"));

        let position = open_position(&world.ctx, TradingMode::Paper).await;
        assert_eq!(position.leverage, 8);
        let signals = world.ctx.book().signals(10).await.unwrap();
        assert_eq!(signals[0].address, SUB);
    }

    #[tokio::test]
    async fn an_opening_is_refused_while_the_stream_is_silent() {
        let world = build(TradingMode::Paper, settings(), false, None).await;
        let outcome = process_fill(&world.ctx, open_fill(1)).await.unwrap();
        assert_eq!(outcome.as_deref(), Some("skipped"));

        let signals = world.ctx.book().signals(10).await.unwrap();
        assert_eq!(signals[0].outcome.as_deref(), Some("skipped"));
        assert_eq!(signals[0].detail.as_deref(), Some("stream_stale"));
        assert!(world.ctx.book().open_positions(None).await.unwrap().is_empty());
        assert!(
            world.info.calls().is_empty(),
            "a refused opening costs no request"
        );
    }

    #[tokio::test]
    async fn a_close_of_the_source_closes_the_position() {
        let world = world(TradingMode::Paper).await;
        process_fill(&world.ctx, open_fill(1)).await.unwrap();
        let outcome = process_fill(&world.ctx, close_fill(2)).await.unwrap();
        assert_eq!(outcome.as_deref(), Some("closed"));

        let open = world
            .ctx
            .book()
            .position_for_coin("BTC", TradingMode::Paper)
            .await
            .unwrap();
        assert!(open.is_none());
        let positions = world.ctx.book().positions(None, 10).await.unwrap();
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].status, PositionStatus::Closed);
        assert_eq!(positions[0].close_reason.as_deref(), Some("source"));
        assert_eq!(world.ctx.book().fills(10).await.unwrap().len(), 2);
        let signals = world.ctx.book().signals(10).await.unwrap();
        assert_eq!(signals[0].kind, SignalKind::Close);
        assert_eq!(signals[0].outcome.as_deref(), Some("closed"));
    }

    #[tokio::test]
    async fn a_turn_of_the_source_closes_the_old_position_and_opens_the_new_one() {
        let world = world(TradingMode::Paper).await;
        process_fill(&world.ctx, open_fill(1)).await.unwrap();
        let outcome = process_fill(&world.ctx, flip_fill(2)).await.unwrap();
        assert_eq!(outcome.as_deref(), Some("opened"));

        let position = open_position(&world.ctx, TradingMode::Paper).await;
        assert_eq!(position.side, PositionSide::Short);
        assert!((position.size - 0.00833).abs() < 1e-12, "size {}", position.size);
        let positions = world.ctx.book().positions(None, 10).await.unwrap();
        assert_eq!(positions.len(), 2);
        assert_eq!(positions[1].side, PositionSide::Long);
        assert_eq!(positions[1].status, PositionStatus::Closed);
        assert_eq!(positions[1].close_reason.as_deref(), Some("source"));
        assert_eq!(world.ctx.book().fills(10).await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn a_live_task_sets_the_leverage_and_sends_the_order() {
        let exchange = FakeExchange::filling();
        let world = build(TradingMode::Live, settings(), true, Some(exchange.clone())).await;

        let outcome = process_fill(&world.ctx, open_fill(1)).await.unwrap();
        assert_eq!(outcome.as_deref(), Some("opened"));

        assert_eq!(exchange.leverage_calls(), vec![(0, 10)]);
        let orders = exchange.orders();
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].coin, "BTC");
        assert_eq!(orders[0].side, OrderSide::Buy);
        assert!((orders[0].size - 0.00833).abs() < 1e-12, "size {}", orders[0].size);
        assert!(
            (orders[0].price - 60_180.0).abs() < 1e-9,
            "price {}",
            orders[0].price
        );
        assert!(!orders[0].reduce_only);
        assert!(orders[0].cloid.starts_with("0x"));

        let position = open_position(&world.ctx, TradingMode::Live).await;
        assert_eq!(position.mode, TradingMode::Live);
        assert_eq!(position.entry_px, 60_180.0);
    }

    #[tokio::test]
    async fn three_refused_orders_in_a_row_pause_further_openings() {
        let exchange = FakeExchange::rejecting();
        let world = build(TradingMode::Live, settings(), true, Some(exchange.clone())).await;

        for tid in 1..=3 {
            let outcome = process_fill(&world.ctx, open_fill(tid)).await.unwrap();
            assert_eq!(outcome.as_deref(), Some("failed"), "fill {tid}");
        }
        let status = world.ctx.guards().status();
        assert_eq!(status.consecutive_errors, 3);
        assert!(status.paused_until_ms > super::super::now_ms());

        let outcome = process_fill(&world.ctx, open_fill(4)).await.unwrap();
        assert_eq!(outcome.as_deref(), Some("skipped"));
        let signals = world.ctx.book().signals(10).await.unwrap();
        assert_eq!(signals[0].detail.as_deref(), Some("exchange_paused"));
        assert_eq!(exchange.orders().len(), 3, "the fourth fill sends no order");
        assert!(world.ctx.book().open_positions(None).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn only_a_fill_that_was_traded_counts_towards_the_latency() {
        let world = world(TradingMode::Paper).await;
        process_fill(&world.ctx, open_fill(1)).await.unwrap();
        assert_eq!(world.ctx.telemetry().summary().count, 1);

        let fill = fill_at(SOURCE, 2, "DOGE", OrderSide::Buy, 1.0, 0.0);
        process_fill(&world.ctx, fill).await.unwrap();
        assert_eq!(world.ctx.telemetry().summary().count, 1);
    }

    #[tokio::test]
    async fn a_position_whose_source_is_gone_is_closed() {
        let world = world(TradingMode::Paper).await;
        process_fill(&world.ctx, open_fill(1)).await.unwrap();
        let position = open_position(&world.ctx, TradingMode::Paper).await;
        world
            .ctx
            .state()
            .set_source(SOURCE, account_at(Vec::new(), position.opened_at_ms + 1));

        reconcile_once(&world.ctx).await;

        let open = world
            .ctx
            .book()
            .position_for_coin("BTC", TradingMode::Paper)
            .await
            .unwrap();
        assert!(open.is_none());
        let positions = world.ctx.book().positions(None, 10).await.unwrap();
        assert_eq!(positions[0].status, PositionStatus::Closed);
        assert_eq!(positions[0].close_reason.as_deref(), Some("source_flat"));
    }

    #[tokio::test]
    async fn a_position_whose_source_still_holds_is_kept() {
        let world = world(TradingMode::Paper).await;
        process_fill(&world.ctx, open_fill(1)).await.unwrap();
        let position = open_position(&world.ctx, TradingMode::Paper).await;
        let source = account_at(
            vec![exchange_position("BTC", 0.5, 10)],
            position.opened_at_ms + 1,
        );
        world.ctx.state().set_source(SOURCE, source);

        reconcile_once(&world.ctx).await;

        let kept = open_position(&world.ctx, TradingMode::Paper).await;
        assert_eq!(kept.id, position.id);
        assert_eq!(kept.status, PositionStatus::Open);
    }

    #[tokio::test]
    async fn a_position_can_be_closed_by_hand_with_a_reason() {
        let world = world(TradingMode::Paper).await;
        process_fill(&world.ctx, open_fill(1)).await.unwrap();
        let position = open_position(&world.ctx, TradingMode::Paper).await;

        assert!(world.ctx.close(&position, "manual").await.unwrap());

        let open = world
            .ctx
            .book()
            .position_for_coin("BTC", TradingMode::Paper)
            .await
            .unwrap();
        assert!(open.is_none());
        let positions = world.ctx.book().positions(None, 10).await.unwrap();
        assert_eq!(positions[0].status, PositionStatus::Closed);
        assert_eq!(positions[0].close_reason.as_deref(), Some("manual"));
    }

    #[tokio::test]
    async fn a_close_that_does_not_fill_stays_pending_and_is_tried_again() {
        let mut answers = vec![Ok(OrderOutcome::Filled {
            total_sz: 0.00833,
            avg_px: 60_180.0,
            oid: 7,
        })];
        answers.extend((0..6).map(|_| Ok(OrderOutcome::Resting { oid: 9 })));
        let exchange = FakeExchange::with_answers(answers);
        let world = build(TradingMode::Live, settings(), true, Some(exchange.clone())).await;

        let opened = process_fill(&world.ctx, open_fill(1)).await.unwrap();
        assert_eq!(opened.as_deref(), Some("opened"));
        // The exchange holds what was opened.
        let own = account(vec![exchange_position("BTC", 0.00833, 10)]);
        world.info.set_account(ACCOUNT, own.clone());
        world.ctx.state().set_account(own);

        let outcome = process_fill(&world.ctx, close_fill(2)).await.unwrap();
        assert_eq!(outcome.as_deref(), Some("pending_close"));
        let pending = open_position(&world.ctx, TradingMode::Live).await;
        assert_eq!(pending.status, PositionStatus::Closing);
        assert_eq!(pending.close_reason.as_deref(), Some("source"));
        assert_eq!(
            exchange.orders().len(),
            7,
            "one opening and six closing attempts"
        );

        reconcile_once(&world.ctx).await;

        let open = world
            .ctx
            .book()
            .position_for_coin("BTC", TradingMode::Live)
            .await
            .unwrap();
        assert!(open.is_none());
        let positions = world.ctx.book().positions(None, 10).await.unwrap();
        assert_eq!(positions[0].status, PositionStatus::Closed);
        assert_eq!(positions[0].close_reason.as_deref(), Some("source"));
        assert_eq!(exchange.orders().len(), 8);
    }

    #[tokio::test]
    async fn the_own_account_is_fetched_without_a_live_task() {
        let world = world(TradingMode::Paper).await;
        let own = unified(Vec::new());
        world.info.set_own(own.clone());

        let (users, _users_rx) = watch::channel(Vec::new());
        poll_once(&world.ctx, &mut PollState::default(), &users).await;

        assert_eq!(world.ctx.state().account(), Some(own));
        let calls = world.info.calls();
        assert!(calls.contains(&format!("own_account:{ACCOUNT}")), "{calls:?}");
        assert!(!calls.contains(&format!("account:{ACCOUNT}")), "{calls:?}");
    }

    #[tokio::test]
    async fn the_reconciler_keeps_the_own_account_of_a_unified_mode() {
        let world = build(
            TradingMode::Live,
            settings(),
            true,
            Some(FakeExchange::filling()),
        )
        .await;
        let opened = process_fill(&world.ctx, open_fill(1)).await.unwrap();
        assert_eq!(opened.as_deref(), Some("opened"));

        // The perps state alone knows neither the balance nor the position.
        let own = unified(vec![exchange_position("BTC", 0.00833, 10)]);
        world.info.set_own(own.clone());
        world.info.set_account(ACCOUNT, account(Vec::new()));

        reconcile_once(&world.ctx).await;

        assert_eq!(world.ctx.state().account(), Some(own));
    }

    #[tokio::test]
    async fn the_info_source_reads_the_market_list_from_the_exchange() {
        let body: &'static str = include_str!("../../tests/fixtures/perps/meta.json");
        let (url, request) = crate::perps::test_server::serve("200 OK", body).await;
        let api = HyperliquidApi::with_client(
            Network::Mainnet,
            &format!("{url}/info"),
            &format!("{url}/exchange"),
            crate::perps::test_server::client(),
        );

        let markets = api.markets().await.unwrap();

        let sent = crate::perps::test_server::request_body(
            &request.await.expect("the server answered"),
        );
        assert_eq!(sent, serde_json::json!({"type": "meta", "dex": ""}));
        let btc = markets
            .iter()
            .find(|market| market.coin == "BTC")
            .expect("BTC");
        assert_eq!((btc.asset, btc.sz_decimals, btc.max_leverage), (0, 5, 40));
    }

    /// A throwaway key from the signing test vectors; it belongs to no account.
    const THROWAWAY_SECRET: &str =
        "0x1aee93e5243e4bde31f122924f718662ab459a9368ebb83b6ec663597e13a332";

    #[tokio::test]
    async fn only_a_stored_api_wallet_whose_address_matches_becomes_the_exchange() {
        let address = AgentSigner::from_hex(THROWAWAY_SECRET)
            .unwrap()
            .address_hex();
        let world = world(TradingMode::Live).await;
        let encrypted = encrypt_private_key(THROWAWAY_SECRET).unwrap();

        let without = build_exchange(world.ctx.book(), world.ctx.settings()).await;
        assert!(without.is_none());

        world
            .ctx
            .book()
            .store_agent(&encrypted.ciphertext, &encrypted.nonce, &address)
            .await
            .unwrap();
        let matching = build_exchange(world.ctx.book(), world.ctx.settings()).await;
        assert!(matching.is_some());

        world
            .ctx
            .book()
            .store_agent(&encrypted.ciphertext, &encrypted.nonce, OTHER)
            .await
            .unwrap();
        let mismatching = build_exchange(world.ctx.book(), world.ctx.settings()).await;
        assert!(mismatching.is_none());
    }

    #[tokio::test]
    async fn a_new_api_wallet_is_picked_up_when_the_engine_reloads() {
        let address = AgentSigner::from_hex(THROWAWAY_SECRET)
            .unwrap()
            .address_hex();
        let world = world(TradingMode::Live).await;
        assert!(world.ctx.exchange().is_none());
        let encrypted = encrypt_private_key(THROWAWAY_SECRET).unwrap();

        world
            .ctx
            .book()
            .store_agent(&encrypted.ciphertext, &encrypted.nonce, &address)
            .await
            .unwrap();
        world.ctx.reload_exchange().await;
        assert!(world.ctx.exchange().is_some());

        assert!(world.ctx.book().clear_agent().await.unwrap());
        world.ctx.reload_exchange().await;
        assert!(world.ctx.exchange().is_none());
    }

    #[tokio::test]
    async fn the_loop_opens_a_position_for_a_fill_of_the_stream() {
        let world = build(TradingMode::Paper, settings(), false, None).await;
        let ctx = Arc::new(world.ctx);
        let (events_tx, events_rx) = mpsc::channel(16);
        let (users_tx, users_rx) = watch::channel(Vec::new());
        let shutdown = Arc::new(Notify::new());
        let running = tokio::spawn(run_loop(
            ctx.clone(),
            events_rx,
            users_tx,
            shutdown.clone(),
        ));

        wait_until(|| {
            users_rx
                .borrow()
                .iter()
                .any(|user| user.eq_ignore_ascii_case(SOURCE))
        })
        .await;
        events_tx.send(StreamEvent::Connected).await.unwrap();
        let mids = HashMap::from([("BTC".to_string(), MID)]);
        events_tx.send(StreamEvent::Mids(mids)).await.unwrap();
        events_tx.send(StreamEvent::Fill(open_fill(1))).await.unwrap();

        let position = wait_for_position(&ctx, TradingMode::Paper)
            .await
            .expect("the position of the loop");
        assert_eq!(position.leverage, 10);
        assert!(ctx.guards().status().connected);

        shutdown.notify_waiters();
        let stop = running.await.unwrap();
        assert_eq!(stop, Stop::Shutdown);
    }

    #[tokio::test]
    async fn the_loop_stops_when_no_task_is_enabled() {
        let world = build(TradingMode::Paper, settings(), false, None).await;
        let mut task = task(&world.ctx).await;
        task.enabled = false;
        world.ctx.book().update_task(task).await.unwrap();

        let ctx = Arc::new(world.ctx);
        let (_events_tx, events_rx) = mpsc::channel(4);
        let (users_tx, _users_rx) = watch::channel(Vec::new());
        let shutdown = Arc::new(Notify::new());

        let stop = run_loop(ctx, events_rx, users_tx, shutdown).await;
        assert_eq!(stop, Stop::NoWork);
    }

    #[test]
    fn the_engine_can_be_shared_between_tasks() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Engine>();
    }

    #[test]
    fn the_service_has_a_name_and_needs_no_other_service() {
        let service = PerpsService;
        assert_eq!(service.name(), "perps");
        assert!(service.dependencies().is_empty());
        assert!(!service.essential());
    }

    #[test]
    fn the_settings_take_the_network_and_the_addresses_from_the_configuration() {
        let config = PerpsConfig {
            network: "Testnet".to_string(),
            account_address: ACCOUNT.to_ascii_uppercase().replace("0X", "0x"),
            vault_address: SUB.to_string(),
            ..PerpsConfig::default()
        };
        let settings = Settings::from_config(&config);
        assert_eq!(settings.network, Network::Testnet);
        assert_eq!(settings.account_address, ACCOUNT);
        assert_eq!(settings.vault_address, SUB);
        assert_eq!(settings.trading_address(), SUB);

        let limits = limits_from_config(&PerpsConfig {
            max_leverage: 10,
            total_margin_usdc: 500.0,
            max_signal_age_ms: 1_500,
            ..PerpsConfig::default()
        });
        assert_eq!(
            limits,
            Limits {
                max_leverage: 10,
                total_margin_usdc: 500.0,
                max_signal_age_ms: 1_500,
                min_order_notional_usdc: 10.0,
            }
        );
    }
}
