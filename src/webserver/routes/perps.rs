// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! The web API of the perps copy module, under `/api/perps`.
//!
//! Reads work while the module is switched off, so tasks can be prepared before
//! anything runs. Writes need a completed setup. Arming a task for live trading
//! needs the module to be switched on, an account address and a stored API wallet;
//! the key itself never leaves the process.

use std::sync::Arc;

use axum::{
    extract::{
        rejection::{JsonRejection, PathRejection, QueryRejection},
        Path, Query,
    },
    middleware::{from_fn, from_fn_with_state},
    response::{IntoResponse as _, Response},
    routing::{get, patch, post},
    Json, Router,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use zeroize::Zeroizing;

use crate::config::PerpsConfig;
use crate::database::catalog;
use crate::errors::DatabaseError;
use crate::i18n::ids;
use crate::perps::api::Network;
use crate::perps::book::{OurFill, PerpsBook, StoredSignal};
use crate::perps::control::{
    self, Ceiling, TaskInput, TaskPatch, Warning, DEFAULT_CLOSE_SLIPPAGE, DEFAULT_COINS,
    DEFAULT_MARGIN_USDC, DEFAULT_MIN_SOURCE_NOTIONAL_USDC, DEFAULT_SLIPPAGE, MAX_CLOSE_SLIPPAGE,
    MAX_LEVERAGE, MAX_MARGIN_USDC, MAX_MIN_SOURCE_NOTIONAL, MAX_SLIPPAGE, MAX_TASKS,
    MIN_MARGIN_USDC, PERPS_LIVE_CONFIRMATION,
};
use crate::perps::error::ControlError;
use crate::perps::info::{AccountState, ExchangePosition};
use crate::perps::limits::GuardStatus;
use crate::perps::mirror::Limits;
use crate::perps::redact;
use crate::perps::service::{self, Engine};
use crate::perps::signer::AgentSigner;
use crate::perps::telemetry::LatencySummary;
use crate::perps::types::{OrderSide, PerpsPosition, PerpsTask, PositionStatus, SignalKind};
use crate::secure_storage::encrypt_private_key;
use crate::trader::paper::TradingMode;
use crate::webserver::api_error::{ApiError, ApiErrorCode};
use crate::webserver::middleware::{full_setup_gate, store_gate};
use crate::webserver::state::AppState;
use crate::webserver::utils::success_response;

/// How many entries a list answers with when the request names no limit.
const DEFAULT_LIMIT: u32 = 100;
/// The most entries a list ever answers with.
const MAX_LIMIT: u32 = 500;
/// The reason recorded for a close the user asked for.
const MANUAL_CLOSE: &str = "manual";

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/status", get(status))
        .route(
            "/tasks",
            get(list_tasks).merge(post(create_task).route_layer(from_fn(full_setup_gate))),
        )
        .route(
            "/tasks/{id}",
            get(get_task).merge(
                patch(update_task)
                    .delete(delete_task)
                    .route_layer(from_fn(full_setup_gate)),
            ),
        )
        .route(
            "/tasks/{id}/mode",
            post(set_task_mode).route_layer(from_fn(full_setup_gate)),
        )
        .route("/positions", get(list_positions))
        .route(
            "/positions/{id}/close",
            post(close_position).route_layer(from_fn(full_setup_gate)),
        )
        .route("/fills", get(list_fills))
        .route("/signals", get(list_signals))
        .route(
            "/credentials",
            post(store_credentials)
                .delete(remove_credentials)
                .route_layer(from_fn(full_setup_gate)),
        )
        .route_layer(from_fn_with_state(&catalog::PERPS, store_gate))
}

/// What stands against arming a task for live trading, if anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiveBlock {
    /// The module is switched off in the configuration.
    ModuleDisabled,
    /// No account address is configured.
    NoAccount,
    /// No API wallet is stored.
    NoApiWallet,
}

/// Why a mode change was not planned.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ModeError {
    /// A rule of the task book stands against it.
    Control(ControlError),
    /// The module is not ready for live trading.
    Blocked(LiveBlock),
}

/// The first thing that stands against arming a task for live trading.
fn live_block(config: &PerpsConfig, api_wallet_stored: bool) -> Option<LiveBlock> {
    if !config.enabled {
        return Some(LiveBlock::ModuleDisabled);
    }
    if !control::is_address(&control::normalize_address(&config.account_address)) {
        return Some(LiveBlock::NoAccount);
    }
    if !api_wallet_stored {
        return Some(LiveBlock::NoApiWallet);
    }
    None
}

/// The task as it would be after the mode change, or what stands against it.
/// The rules of the task book come first: without the phrase nothing is armed,
/// whatever the module looks like.
fn plan_mode_change(
    task: &PerpsTask,
    requested: TradingMode,
    confirmation: Option<&str>,
    open_positions: usize,
    config: &PerpsConfig,
    api_wallet_stored: bool,
) -> Result<PerpsTask, ModeError> {
    let mode = control::mode_change_allowed(task, requested, confirmation, open_positions)
        .map_err(ModeError::Control)?;
    if mode == TradingMode::Live {
        if let Some(block) = live_block(config, api_wallet_stored) {
            return Err(ModeError::Blocked(block));
        }
    }
    Ok(PerpsTask {
        mode,
        ..task.clone()
    })
}

/// A task with the number of positions it holds open right now.
#[derive(Serialize)]
struct TaskView {
    #[serde(flatten)]
    task: PerpsTask,
    open_positions: usize,
}

#[derive(Serialize)]
struct TaskResponse {
    task: TaskView,
    warning: Option<Warning>,
}

#[derive(Serialize)]
struct TaskList {
    tasks: Vec<TaskView>,
}

/// An open position, valued at the current mark when the module is running.
#[derive(Serialize)]
struct PositionView {
    #[serde(flatten)]
    position: PerpsPosition,
    mark_px: Option<f64>,
    unrealized_pnl_usdc: Option<f64>,
    notional_usdc: Option<f64>,
}

#[derive(Serialize)]
struct PositionList {
    positions: Vec<PositionView>,
}

#[derive(Serialize)]
struct FillView {
    id: i64,
    task_id: i64,
    position_id: i64,
    coin: String,
    side: OrderSide,
    size: f64,
    price: f64,
    fee_usdc: f64,
    realized_pnl_usdc: f64,
    reduce_only: bool,
    cloid: String,
    oid: Option<u64>,
    mode: TradingMode,
    at_ms: i64,
}

#[derive(Serialize)]
struct FillList {
    fills: Vec<FillView>,
}

#[derive(Serialize)]
struct SignalView {
    id: i64,
    task_id: i64,
    address: String,
    tid: u64,
    coin: String,
    kind: SignalKind,
    px: f64,
    sz: f64,
    time_ms: i64,
    claimed_at_ms: i64,
    outcome: Option<String>,
    detail: Option<String>,
}

#[derive(Serialize)]
struct SignalList {
    signals: Vec<SignalView>,
}

/// Whether an API wallet is stored, and which one: never more than its short form.
#[derive(Serialize)]
struct ApiWalletView {
    stored: bool,
    address_masked: Option<String>,
    stored_at_ms: Option<i64>,
}

#[derive(Serialize)]
struct ExchangePositionView {
    coin: String,
    szi: f64,
    entry_px: f64,
    cross: bool,
    leverage: u32,
    liquidation_px: Option<f64>,
    margin_used: f64,
    position_value: f64,
    unrealized_pnl: f64,
}

#[derive(Serialize)]
struct AccountView {
    account_value: f64,
    total_margin_used: f64,
    withdrawable: f64,
    fetched_at_ms: i64,
    /// `true` when the balance is the spot balance of a unified account.
    spot_collateral: bool,
    positions: Vec<ExchangePositionView>,
}

#[derive(Serialize)]
struct LimitsView {
    max_leverage: u32,
    total_margin_usdc: f64,
    max_signal_age_ms: i64,
    min_order_notional_usdc: f64,
}

/// What a new task starts with.
#[derive(Serialize)]
struct DefaultsView {
    coins: Vec<&'static str>,
    margin_per_trade_usdc: f64,
    max_leverage: u32,
    min_source_notional_usdc: f64,
    slippage_pct: f64,
    close_slippage_pct: f64,
    live_confirmation: &'static str,
}

#[derive(Serialize)]
struct StatusResponse {
    enabled: bool,
    network: &'static str,
    running: bool,
    account_configured: bool,
    account_masked: Option<String>,
    vault_configured: bool,
    vault_masked: Option<String>,
    api_wallet: ApiWalletView,
    guards: Option<GuardStatus>,
    latency: Option<LatencySummary>,
    mids_at_ms: Option<i64>,
    account: Option<AccountView>,
    limits: LimitsView,
    defaults: DefaultsView,
    tasks: usize,
    live_tasks: usize,
    open_positions: usize,
}

/// The mode a task should be moved to, with the phrase that confirms live trading.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModeRequest {
    mode: TradingMode,
    #[serde(default)]
    confirmation: Option<String>,
}

/// The private key of the API wallet. It is never logged and never answered.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CredentialsRequest {
    private_key: String,
}

/// The mode and the size of a list.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ListQuery {
    mode: Option<TradingMode>,
    limit: Option<u32>,
}

impl ListQuery {
    /// The requested limit, kept between one and the maximum.
    fn limit(&self) -> u32 {
        self.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT)
    }
}

impl From<OurFill> for FillView {
    fn from(fill: OurFill) -> Self {
        Self {
            id: fill.id,
            task_id: fill.task_id,
            position_id: fill.position_id,
            coin: fill.coin,
            side: fill.side,
            size: fill.size,
            price: fill.price,
            fee_usdc: fill.fee_usdc,
            realized_pnl_usdc: fill.realized_pnl_usdc,
            reduce_only: fill.reduce_only,
            cloid: fill.cloid,
            oid: fill.oid,
            mode: fill.mode,
            at_ms: fill.at_ms,
        }
    }
}

impl From<ExchangePosition> for ExchangePositionView {
    fn from(position: ExchangePosition) -> Self {
        Self {
            coin: position.coin,
            szi: position.szi,
            entry_px: position.entry_px,
            cross: position.cross,
            leverage: position.leverage,
            liquidation_px: position.liquidation_px,
            margin_used: position.margin_used,
            position_value: position.position_value,
            unrealized_pnl: position.unrealized_pnl,
        }
    }
}

impl From<AccountState> for AccountView {
    fn from(account: AccountState) -> Self {
        Self {
            account_value: account.account_value,
            total_margin_used: account.total_margin_used,
            withdrawable: account.withdrawable,
            fetched_at_ms: account.fetched_at_ms,
            spot_collateral: account.spot_collateral,
            positions: account
                .positions
                .into_iter()
                .map(ExchangePositionView::from)
                .collect(),
        }
    }
}

impl From<Limits> for LimitsView {
    fn from(limits: Limits) -> Self {
        Self {
            max_leverage: limits.max_leverage,
            total_margin_usdc: limits.total_margin_usdc,
            max_signal_age_ms: limits.max_signal_age_ms,
            min_order_notional_usdc: limits.min_order_notional_usdc,
        }
    }
}

/// The configuration of the module; the inert default when none is loaded.
fn config() -> PerpsConfig {
    crate::config::try_with_config(|config| config.perps.clone()).unwrap_or_default()
}

fn ceiling(config: &PerpsConfig) -> Ceiling {
    Ceiling {
        max_leverage: config.max_leverage,
        total_margin_usdc: config.total_margin_usdc,
    }
}

fn store_failed(error: &str) -> Response {
    ApiError::new(ApiErrorCode::DatabaseError, ids::ERRORS_PERPS_STORE_FAILED)
        .details(redact(error))
        .into_response()
}

/// A read from the book, or the answer for a store that failed.
fn stored<T>(result: Result<T, DatabaseError>) -> Result<T, Response> {
    result.map_err(|error| store_failed(&error.to_string()))
}

fn book() -> Result<PerpsBook, Response> {
    service::open_book().map_err(|error| store_failed(&error))
}

/// A request the handler could not read: body, path or query.
fn rejected(details: String) -> Response {
    ApiError::new(ApiErrorCode::InvalidInput, ids::ERRORS_PERPS_REQUEST_REJECTED)
        .details(details)
        .into_response()
}

fn rejected_body(rejection: JsonRejection) -> Response {
    rejected(rejection.body_text())
}

fn rejected_path(rejection: PathRejection) -> Response {
    rejected(rejection.body_text())
}

fn rejected_query(rejection: QueryRejection) -> Response {
    rejected(rejection.body_text())
}

/// A credentials request of an unknown shape; without details, so that nothing
/// of what was sent comes back.
fn rejected_credentials() -> Response {
    ApiError::new(ApiErrorCode::InvalidInput, ids::ERRORS_PERPS_REQUEST_REJECTED).into_response()
}

/// The JSON object of a task request, read into `T`. A struct with a default for
/// every field reads `[]` as an empty request, so the body has to be an object
/// before it is read.
fn task_body<T: DeserializeOwned>(
    body: Result<Json<Map<String, Value>>, JsonRejection>,
) -> Result<T, Response> {
    let Json(fields) = body.map_err(rejected_body)?;
    serde_json::from_value(Value::Object(fields)).map_err(|error| rejected(error.to_string()))
}

fn task_not_found() -> Response {
    ApiError::new(ApiErrorCode::NotFound, ids::ERRORS_PERPS_TASK_NOT_FOUND).into_response()
}

fn position_not_found() -> Response {
    ApiError::new(ApiErrorCode::NotFound, ids::ERRORS_PERPS_POSITION_NOT_FOUND).into_response()
}

fn engine_unavailable() -> Response {
    ApiError::new(ApiErrorCode::ServiceUnavailable, ids::ERRORS_PERPS_ENGINE_UNAVAILABLE)
        .into_response()
}

/// A limit as the message shows it: without a trailing `.0`.
fn number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

fn control_error(error: &ControlError, ceiling: Ceiling) -> Response {
    use ApiErrorCode as Code;

    let (code, id) = match error {
        ControlError::InvalidName => (Code::InvalidInput, ids::ERRORS_PERPS_INVALID_NAME),
        ControlError::InvalidAddress => (Code::InvalidInput, ids::ERRORS_PERPS_INVALID_ADDRESS),
        ControlError::NoMarkets => (Code::InvalidInput, ids::ERRORS_PERPS_NO_MARKETS),
        ControlError::InvalidMarket(_) => (Code::InvalidInput, ids::ERRORS_PERPS_INVALID_MARKET),
        ControlError::InvalidMargin => (Code::InvalidInput, ids::ERRORS_PERPS_INVALID_MARGIN),
        ControlError::InvalidLeverage => (Code::InvalidInput, ids::ERRORS_PERPS_INVALID_LEVERAGE),
        ControlError::InvalidMinNotional => {
            (Code::InvalidInput, ids::ERRORS_PERPS_INVALID_MIN_NOTIONAL)
        }
        ControlError::InvalidSlippage => (Code::InvalidInput, ids::ERRORS_PERPS_INVALID_SLIPPAGE),
        ControlError::TaskLimit => (Code::TaskLimit, ids::ERRORS_PERPS_TASK_LIMIT),
        ControlError::LiveConfirmationRequired => (
            Code::LiveConfirmationRequired,
            ids::ERRORS_PERPS_LIVE_CONFIRMATION_REQUIRED,
        ),
        ControlError::DuplicateAddress => (Code::Conflict, ids::ERRORS_PERPS_DUPLICATE_ADDRESS),
        ControlError::TaskPaused => (Code::Conflict, ids::ERRORS_PERPS_TASK_PAUSED),
        ControlError::OpenPositions => (Code::OpenPositions, ids::ERRORS_PERPS_OPEN_POSITIONS),
        ControlError::TaskLive => (Code::TaskLive, ids::ERRORS_PERPS_TASK_LIVE),
    };
    let api = ApiError::new(code, id);
    match error {
        ControlError::InvalidMarket(market) => api.text_arg("market", market.clone()),
        ControlError::InvalidMargin => api
            .text_arg("minimum", number(MIN_MARGIN_USDC))
            .text_arg(
                "maximum",
                number(MAX_MARGIN_USDC.min(ceiling.total_margin_usdc)),
            ),
        ControlError::InvalidLeverage => {
            api.text_arg("maximum", MAX_LEVERAGE.min(ceiling.max_leverage).to_string())
        }
        ControlError::InvalidMinNotional => {
            api.text_arg("maximum", number(MAX_MIN_SOURCE_NOTIONAL))
        }
        ControlError::TaskLimit => api.count_arg("maximum", MAX_TASKS as i64),
        ControlError::InvalidSlippage => api.details(format!(
            "slippage_pct must be greater than 0 and at most {MAX_SLIPPAGE}; \
             close_slippage_pct must be greater than 0 and at most {MAX_CLOSE_SLIPPAGE}"
        )),
        _ => api,
    }
    .into_response()
}

fn mode_error(error: &ModeError, ceiling: Ceiling) -> Response {
    match error {
        ModeError::Control(error) => control_error(error, ceiling),
        ModeError::Blocked(LiveBlock::ModuleDisabled) => {
            ApiError::new(
                ApiErrorCode::LiveUnavailable,
                ids::ERRORS_PERPS_LIVE_UNAVAILABLE,
            )
            .into_response()
        }
        ModeError::Blocked(LiveBlock::NoAccount) => {
            ApiError::new(
                ApiErrorCode::NotConfigured,
                ids::ERRORS_PERPS_ACCOUNT_MISSING,
            )
            .into_response()
        }
        ModeError::Blocked(LiveBlock::NoApiWallet) => {
            ApiError::new(
                ApiErrorCode::Conflict,
                ids::ERRORS_PERPS_API_WALLET_MISSING,
            )
            .into_response()
        }
    }
}

/// The positions of one task that are open or closing.
fn open_of(open: &[PerpsPosition], task_id: i64) -> usize {
    open.iter()
        .filter(|position| position.task_id == task_id)
        .count()
}

fn task_view(task: &PerpsTask, open: &[PerpsPosition]) -> TaskView {
    TaskView {
        task: task.clone(),
        open_positions: open_of(open, task.id),
    }
}

/// A signal as the list shows it: an address in a detail is replaced.
fn signal_view(signal: StoredSignal) -> SignalView {
    SignalView {
        id: signal.id,
        task_id: signal.task_id,
        address: signal.address,
        tid: signal.tid,
        coin: signal.coin,
        kind: signal.kind,
        px: signal.px,
        sz: signal.sz,
        time_ms: signal.time_ms,
        claimed_at_ms: signal.claimed_at_ms,
        outcome: signal.outcome.map(|outcome| redact(&outcome)),
        detail: signal.detail.map(|detail| redact(&detail)),
    }
}

fn position_view(position: &PerpsPosition, engine: Option<&Engine>) -> PositionView {
    let mark = engine
        .and_then(|engine| engine.state().mid(&position.coin))
        .filter(|price| price.is_finite() && *price > 0.0);
    PositionView {
        position: position.clone(),
        mark_px: mark,
        unrealized_pnl_usdc: mark
            .map(|mark| (mark - position.entry_px) * position.size * position.side.sign()),
        notional_usdc: mark.map(|mark| position.size * mark),
    }
}

/// The API wallet is not touched while an armed task trades with it.
fn wallet_locked(tasks: &[PerpsTask]) -> Result<(), Response> {
    if tasks
        .iter()
        .any(|task| task.mode == TradingMode::Live && task.enabled)
    {
        return Err(ApiError::new(
            ApiErrorCode::TaskLive,
            ids::ERRORS_PERPS_TASK_LIVE_WALLET,
        )
        .into_response());
    }
    Ok(())
}

async fn status() -> Result<Response, Response> {
    let config = config();
    let book = book()?;
    let tasks = stored(book.list_tasks().await)?;
    let open = stored(book.open_positions(None).await)?;
    let agent = stored(book.load_agent().await)?;
    let engine = service::engine();

    let account = control::normalize_address(&config.account_address);
    let account_configured = control::is_address(&account);
    let vault = control::normalize_address(&config.vault_address);
    let vault_configured = control::is_address(&vault);

    let network = match &engine {
        Some(engine) => engine.settings().network,
        None => Network::parse(&config.network).unwrap_or(Network::Mainnet),
    };
    let limits = match &engine {
        Some(engine) => *engine.limits(),
        None => service::limits_from_config(&config),
    };
    let state = engine.as_ref().map(|engine| engine.state());
    let mids_at_ms = state
        .map(|state| state.mids_at_ms())
        .filter(|at| *at > 0);

    Ok(success_response(StatusResponse {
        enabled: config.enabled,
        network: network.as_str(),
        running: engine.is_some(),
        account_configured,
        account_masked: account_configured.then(|| control::short_address(&account)),
        vault_configured,
        vault_masked: vault_configured.then(|| control::short_address(&vault)),
        api_wallet: ApiWalletView {
            stored: agent.is_some(),
            address_masked: agent
                .as_ref()
                .map(|agent| control::short_address(&agent.address)),
            stored_at_ms: agent.as_ref().map(|agent| agent.stored_at_ms),
        },
        guards: engine.as_ref().map(|engine| engine.guards().status()),
        latency: engine.as_ref().map(|engine| engine.telemetry().summary()),
        mids_at_ms,
        account: state
            .and_then(|state| state.account())
            .map(AccountView::from),
        limits: LimitsView::from(limits),
        defaults: DefaultsView {
            coins: DEFAULT_COINS.to_vec(),
            margin_per_trade_usdc: DEFAULT_MARGIN_USDC,
            max_leverage: MAX_LEVERAGE,
            min_source_notional_usdc: DEFAULT_MIN_SOURCE_NOTIONAL_USDC,
            slippage_pct: DEFAULT_SLIPPAGE,
            close_slippage_pct: DEFAULT_CLOSE_SLIPPAGE,
            live_confirmation: PERPS_LIVE_CONFIRMATION,
        },
        tasks: tasks.len(),
        live_tasks: tasks
            .iter()
            .filter(|task| task.mode == TradingMode::Live)
            .count(),
        open_positions: open.len(),
    }))
}

async fn list_tasks() -> Result<Response, Response> {
    let book = book()?;
    let tasks = stored(book.list_tasks().await)?;
    let open = stored(book.open_positions(None).await)?;
    Ok(success_response(TaskList {
        tasks: tasks.iter().map(|task| task_view(task, &open)).collect(),
    }))
}

async fn get_task(path: Result<Path<i64>, PathRejection>) -> Result<Response, Response> {
    let Path(id) = path.map_err(rejected_path)?;
    let book = book()?;
    let Some(task) = stored(book.get_task(id).await)? else {
        return Err(task_not_found());
    };
    let open = stored(book.open_positions(None).await)?;
    Ok(success_response(TaskResponse {
        task: task_view(&task, &open),
        warning: None,
    }))
}

async fn create_task(
    body: Result<Json<Map<String, Value>>, JsonRejection>,
) -> Result<Response, Response> {
    let input: TaskInput = task_body(body)?;
    let book = book()?;
    let existing = stored(book.list_tasks().await)?;
    let ceiling = ceiling(&config());
    let new_task = control::validate_new_task(input, &existing, ceiling)
        .map_err(|error| control_error(&error, ceiling))?;
    let task = stored(book.insert_task(new_task).await)?;
    Ok(success_response(TaskResponse {
        task: task_view(&task, &[]),
        warning: None,
    }))
}

async fn update_task(
    path: Result<Path<i64>, PathRejection>,
    body: Result<Json<Map<String, Value>>, JsonRejection>,
) -> Result<Response, Response> {
    let Path(id) = path.map_err(rejected_path)?;
    let patch: TaskPatch = task_body(body)?;
    let book = book()?;
    let Some(task) = stored(book.get_task(id).await)? else {
        return Err(task_not_found());
    };
    let existing = stored(book.list_tasks().await)?;
    let open = stored(book.open_positions(None).await)?;
    let ceiling = ceiling(&config());
    let update =
        control::validate_update(&task, patch, &existing, ceiling, open_of(&open, id))
            .map_err(|error| control_error(&error, ceiling))?;
    if !stored(book.update_task(update.task).await)? {
        return Err(task_not_found());
    }
    let task = stored(book.get_task(id).await)?.ok_or_else(task_not_found)?;
    Ok(success_response(TaskResponse {
        task: task_view(&task, &open),
        warning: update.warning,
    }))
}

async fn delete_task(path: Result<Path<i64>, PathRejection>) -> Result<Response, Response> {
    let Path(id) = path.map_err(rejected_path)?;
    let book = book()?;
    let Some(task) = stored(book.get_task(id).await)? else {
        return Err(task_not_found());
    };
    let open = stored(book.open_positions(None).await)?;
    let ceiling = ceiling(&config());
    control::delete_allowed(&task, open_of(&open, id))
        .map_err(|error| control_error(&error, ceiling))?;
    if !stored(book.delete_task(id).await)? {
        return Err(task_not_found());
    }
    Ok(success_response(json!({ "deleted": true })))
}

async fn set_task_mode(
    path: Result<Path<i64>, PathRejection>,
    body: Result<Json<ModeRequest>, JsonRejection>,
) -> Result<Response, Response> {
    let Path(id) = path.map_err(rejected_path)?;
    let Json(request) = body.map_err(rejected_body)?;
    let book = book()?;
    let Some(task) = stored(book.get_task(id).await)? else {
        return Err(task_not_found());
    };
    let open = stored(book.open_positions(None).await)?;
    let api_wallet_stored = stored(book.load_agent().await)?.is_some();
    let config = config();
    let ceiling = ceiling(&config);
    let next = plan_mode_change(
        &task,
        request.mode,
        request.confirmation.as_deref(),
        open_of(&open, id),
        &config,
        api_wallet_stored,
    )
    .map_err(|error| mode_error(&error, ceiling))?;
    if !stored(book.update_task(next).await)? {
        return Err(task_not_found());
    }
    let task = stored(book.get_task(id).await)?.ok_or_else(task_not_found)?;
    Ok(success_response(TaskResponse {
        task: task_view(&task, &open),
        warning: None,
    }))
}

async fn list_positions(
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Response, Response> {
    let Query(query) = query.map_err(rejected_query)?;
    let book = book()?;
    let mut positions = stored(book.open_positions(query.mode).await)?;
    positions.truncate(query.limit() as usize);
    let engine = service::engine();
    Ok(success_response(PositionList {
        positions: positions
            .iter()
            .map(|position| position_view(position, engine.as_deref()))
            .collect(),
    }))
}

async fn list_fills(query: Result<Query<ListQuery>, QueryRejection>) -> Result<Response, Response> {
    let Query(query) = query.map_err(rejected_query)?;
    let book = book()?;
    // The limit counts the fills of the requested mode, however many fills of
    // another mode are newer.
    let fills = match query.mode {
        Some(mode) => stored(book.fills_in_mode(mode, query.limit()).await)?,
        None => stored(book.fills(query.limit()).await)?,
    };
    Ok(success_response(FillList {
        fills: fills.into_iter().map(FillView::from).collect(),
    }))
}

async fn list_signals(
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Response, Response> {
    let Query(query) = query.map_err(rejected_query)?;
    let book = book()?;
    // A signal has no mode of its own; it belongs to the mode of its task. The
    // limit counts the signals of that mode, however many newer ones there are.
    let signals = match query.mode {
        Some(mode) => stored(book.signals_in_mode(mode, query.limit()).await)?,
        None => stored(book.signals(query.limit()).await)?,
    };
    Ok(success_response(SignalList {
        signals: signals.into_iter().map(signal_view).collect(),
    }))
}

async fn close_position(path: Result<Path<i64>, PathRejection>) -> Result<Response, Response> {
    let Path(id) = path.map_err(rejected_path)?;
    let book = book()?;
    let position = stored(book.get_position(id).await)?
        .filter(|position| position.status != PositionStatus::Closed)
        .ok_or_else(position_not_found)?;
    let engine = service::engine().ok_or_else(engine_unavailable)?;
    match engine.close(&position, MANUAL_CLOSE).await {
        Ok(closed) => Ok(success_response(json!({ "closed": closed }))),
        Err(error) => Err(ApiError::new(
            ApiErrorCode::UpstreamError,
            ids::ERRORS_PERPS_CLOSE_FAILED,
        )
        .details(redact(&error))
        .into_response()),
    }
}

async fn store_credentials(
    body: Result<Json<CredentialsRequest>, JsonRejection>,
) -> Result<Response, Response> {
    let Json(request) = body.map_err(|_| rejected_credentials())?;
    let book = book()?;
    wallet_locked(&stored(book.list_tasks().await)?)?;
    // The key is wiped from memory when the handler returns.
    let secret = Zeroizing::new(request.private_key);
    let signer =
        AgentSigner::from_hex(secret.as_str()).map_err(|_| invalid_key())?;
    let address = signer.address_hex();
    let sealed = encrypt_private_key(secret.as_str()).map_err(|_| key_storage_failed())?;
    stored(book.store_agent(&sealed.ciphertext, &sealed.nonce, &address).await)?;
    if let Some(engine) = service::engine() {
        engine.reload_exchange().await;
    }
    Ok(success_response(json!({
        "stored": true,
        "address_masked": control::short_address(&address),
    })))
}

async fn remove_credentials() -> Result<Response, Response> {
    let book = book()?;
    wallet_locked(&stored(book.list_tasks().await)?)?;
    let removed = stored(book.clear_agent().await)?;
    if let Some(engine) = service::engine() {
        engine.reload_exchange().await;
    }
    Ok(success_response(json!({ "removed": removed })))
}

fn invalid_key() -> Response {
    ApiError::new(ApiErrorCode::InvalidInput, ids::ERRORS_PERPS_INVALID_KEY).into_response()
}

fn key_storage_failed() -> Response {
    ApiError::new(
        ApiErrorCode::DatabaseError,
        ids::ERRORS_PERPS_KEY_STORAGE_FAILED,
    )
    .into_response()
}

#[cfg(test)]
#[allow(clippy::await_holding_lock)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use axum::Router;
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use crate::config::PerpsConfig;
    use crate::perps::actions::OrderOutcome;
    use crate::perps::api::Network;
    use crate::perps::book::{NewSignal, NewTask, OurFill};
    use crate::perps::control::{short_address, PERPS_LIVE_CONFIRMATION};
    use crate::perps::error::ControlError;
    use crate::perps::executor::{Exchange, OrderRequest};
    use crate::perps::info::{AccountState, ExchangePosition, MarketInfo};
    use crate::perps::mirror::Limits;
    use crate::perps::service::{
        open_book, publish_engine, withdraw_engine, Engine, InfoSource, Settings,
    };
    use crate::perps::signer::AgentSigner;
    use crate::perps::types::{
        OrderSide, PerpsPosition, PerpsTask, PositionSide, PositionStatus, SignalKind,
    };
    use crate::trader::paper::TradingMode;
    use crate::webserver::state::AppState;

    use super::{live_block, plan_mode_change, routes, LiveBlock, ModeError};

    const ADDRESS: &str = "0x1234567890abcdef1234567890abcdef12345678";
    const OTHER_ADDRESS: &str = "0xabcdefabcdefabcdefabcdefabcdefabcdefabcd";
    const THIRD_ADDRESS: &str = "0x0123456789abcdef0123456789abcdef01234567";
    const ACCOUNT: &str = "0x3333333333333333333333333333333333333333";
    /// A throwaway key that signs nothing but this test; it belongs to no account.
    const THROWAWAY_SECRET: &str =
        "0x0000000000000000000000000000000000000000000000000000000000000001";

    /// A router on a perps store of its own, with the setup complete and no engine.
    struct Fixture {
        _guard: std::sync::MutexGuard<'static, ()>,
        _directory: tempfile::TempDir,
        initialization: bool,
        promo: bool,
        router: Router,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            // SAFETY: the lock is still held; see `start`.
            unsafe { std::env::remove_var("SCREENERBOT_PERPS_DB") };
            crate::global::INITIALIZATION_COMPLETE.store(self.initialization, Ordering::SeqCst);
            crate::webserver::promo::PROMO_FIXTURES_ENABLED.store(self.promo, Ordering::SeqCst);
            withdraw_engine();
        }
    }

    fn start() -> Fixture {
        let guard = crate::paths::ENV_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let directory = tempfile::tempdir().expect("temporary directory");
        // SAFETY: the lock above is held until the fixture is dropped, so no other
        // test of this process reads the variable at this time.
        unsafe { std::env::set_var("SCREENERBOT_PERPS_DB", directory.path().join("perps.db")) };
        let initialization =
            crate::global::INITIALIZATION_COMPLETE.swap(true, Ordering::SeqCst);
        let promo = crate::webserver::promo::PROMO_FIXTURES_ENABLED.swap(false, Ordering::SeqCst);
        withdraw_engine();
        Fixture {
            _guard: guard,
            _directory: directory,
            initialization,
            promo,
            router: routes().with_state(Arc::new(AppState::new())),
        }
    }

    async fn send(
        router: &Router,
        method: &str,
        uri: &str,
        body: Option<&str>,
    ) -> (StatusCode, String) {
        let mut request = Request::builder().method(method).uri(uri);
        let payload = match body {
            Some(text) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                Body::from(text.to_owned())
            }
            None => Body::empty(),
        };
        let response = router
            .clone()
            .oneshot(request.body(payload).expect("request"))
            .await
            .expect("response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn call(
        router: &Router,
        method: &str,
        uri: &str,
        body: Option<&str>,
    ) -> (StatusCode, Value) {
        let (status, text) = send(router, method, uri, body).await;
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    fn error_code(value: &Value) -> &str {
        value["error"]["code"].as_str().unwrap_or_default()
    }

    fn error_id(value: &Value) -> &str {
        value["error"]["text"]["id"].as_str().unwrap_or_default()
    }

    /// A valid task request with a name and markets that need normalising.
    fn input(address: &str) -> Value {
        json!({
            "name": "  top trader  ",
            "address": address,
            "coins": ["btc", "ETH", "BTC", " sol "],
        })
    }

    async fn create(router: &Router, body: &Value) -> (StatusCode, Value) {
        call(router, "POST", "/tasks", Some(&body.to_string())).await
    }

    async fn create_one(router: &Router) -> i64 {
        let (status, body) = create(router, &input(ADDRESS)).await;
        assert_eq!(status, StatusCode::OK);
        body["task"]["id"].as_i64().expect("task id")
    }

    /// The info endpoint the routes never ask; the state is put in place directly.
    struct QuietInfo;

    #[async_trait]
    impl InfoSource for QuietInfo {
        async fn markets(&self) -> Result<Vec<MarketInfo>, String> {
            Ok(Vec::new())
        }

        async fn account(&self, _user: &str) -> Result<AccountState, String> {
            Err("offline".to_string())
        }

        async fn own_account(&self, _user: &str) -> Result<AccountState, String> {
            Err("offline".to_string())
        }

        async fn mids(&self) -> Result<HashMap<String, f64>, String> {
            Ok(HashMap::new())
        }

        async fn sub_accounts(&self, _user: &str) -> Result<Vec<String>, String> {
            Ok(Vec::new())
        }
    }

    /// An exchange that fills every order, or refuses every one.
    struct FakeExchange {
        reject: bool,
        orders: Mutex<Vec<OrderRequest>>,
    }

    impl FakeExchange {
        fn new(reject: bool) -> Arc<Self> {
            Arc::new(FakeExchange {
                reject,
                orders: Mutex::new(Vec::new()),
            })
        }

        fn orders(&self) -> Vec<OrderRequest> {
            self.orders.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Exchange for FakeExchange {
        async fn set_leverage(&self, _asset: u32, _leverage: u32) -> Result<(), String> {
            Ok(())
        }

        async fn place_order(&self, order: &OrderRequest) -> Result<OrderOutcome, String> {
            self.orders.lock().unwrap().push(order.clone());
            if self.reject {
                return Ok(OrderOutcome::Rejected("Insufficient margin".to_string()));
            }
            Ok(OrderOutcome::Filled {
                total_sz: order.size,
                avg_px: order.price,
                oid: 7,
            })
        }
    }

    /// An engine on the store of the fixture, with BTC at 61 000 and a live stream.
    fn engine(exchange: Option<Arc<dyn Exchange>>) -> Arc<Engine> {
        let settings = Settings {
            network: Network::Mainnet,
            account_address: ACCOUNT.to_string(),
            vault_address: String::new(),
        };
        let mut engine = Engine::new(
            open_book().expect("book"),
            Arc::new(QuietInfo),
            settings,
            Limits::default(),
        )
        .with_close_delay(Duration::ZERO);
        if let Some(exchange) = exchange {
            engine = engine.with_exchange(exchange);
        }
        engine.state().set_markets(vec![MarketInfo {
            coin: "BTC".to_string(),
            asset: 0,
            sz_decimals: 5,
            max_leverage: 40,
        }]);
        engine
            .state()
            .set_mids(HashMap::from([("BTC".to_string(), 61_000.0)]), crate::perps::now_ms());
        engine.guards().record_connected();
        engine.guards().record_stream_message(crate::perps::now_ms());
        Arc::new(engine)
    }

    /// A long BTC position of 0.00833 at 60 000, as the book would have opened it.
    async fn open_position(task_id: i64, mode: TradingMode) -> PerpsPosition {
        open_book()
            .expect("book")
            .insert_position(PerpsPosition {
                id: 0,
                task_id,
                coin: "BTC".to_string(),
                side: PositionSide::Long,
                size: 0.00833,
                entry_px: 60_000.0,
                leverage: 10,
                margin_usdc: 50.0,
                mode,
                status: PositionStatus::Open,
                close_reason: None,
                opened_at_ms: 1_700_000_000_000,
                closed_at_ms: None,
                source_tid: 42,
            })
            .await
            .expect("position")
    }

    async fn live_task(enabled: bool) -> PerpsTask {
        live_task_on("SOL", enabled).await
    }

    async fn live_task_on(coin: &str, enabled: bool) -> PerpsTask {
        open_book()
            .expect("book")
            .insert_task(NewTask {
                name: "live".to_string(),
                address: ADDRESS.to_string(),
                coins: vec![coin.to_string()],
                enabled,
                mode: TradingMode::Live,
                margin_per_trade_usdc: 50.0,
                max_leverage: 20,
                min_source_notional_usdc: 100.0,
                slippage_pct: 0.003,
                close_slippage_pct: 0.01,
            })
            .await
            .expect("task")
    }

    #[tokio::test]
    async fn the_status_of_an_idle_module_shows_its_configuration() {
        let fixture = start();

        let (status, body) = call(&fixture.router, "GET", "/status", None).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["enabled"], false);
        assert_eq!(body["network"], "mainnet");
        assert_eq!(body["running"], false);
        assert_eq!(body["account_configured"], false);
        assert!(body["account_masked"].is_null());
        assert_eq!(body["vault_configured"], false);
        assert!(body["vault_masked"].is_null());
        assert_eq!(body["api_wallet"]["stored"], false);
        assert!(body["api_wallet"]["address_masked"].is_null());
        assert!(body["guards"].is_null());
        assert!(body["latency"].is_null());
        assert!(body["mids_at_ms"].is_null());
        assert!(body["account"].is_null());
        assert_eq!(body["limits"]["max_leverage"], 20);
        assert_eq!(body["limits"]["total_margin_usdc"], 300.0);
        assert_eq!(body["limits"]["max_signal_age_ms"], 2_000);
        assert_eq!(body["limits"]["min_order_notional_usdc"], 10.0);
        assert_eq!(body["defaults"]["coins"], json!(["BTC", "ETH", "SOL"]));
        assert_eq!(body["defaults"]["margin_per_trade_usdc"], 50.0);
        assert_eq!(body["defaults"]["max_leverage"], 20);
        assert_eq!(body["defaults"]["min_source_notional_usdc"], 100.0);
        assert_eq!(body["defaults"]["slippage_pct"], 0.003);
        assert_eq!(body["defaults"]["close_slippage_pct"], 0.01);
        assert_eq!(body["defaults"]["live_confirmation"], PERPS_LIVE_CONFIRMATION);
        assert_eq!(body["tasks"], 0);
        assert_eq!(body["live_tasks"], 0);
        assert_eq!(body["open_positions"], 0);
    }

    #[tokio::test]
    async fn the_status_of_a_running_module_shows_guards_latency_and_the_account() {
        let fixture = start();
        let engine = engine(None);
        engine.telemetry().record(120);
        engine.state().set_account(AccountState {
            positions: vec![ExchangePosition {
                coin: "BTC".to_string(),
                szi: 0.5,
                entry_px: 60_000.0,
                cross: false,
                leverage: 10,
                liquidation_px: Some(54_000.0),
                margin_used: 3_000.0,
                position_value: 30_500.0,
                unrealized_pnl: 500.0,
            }],
            account_value: 5_000.0,
            total_margin_used: 3_000.0,
            withdrawable: 2_000.0,
            fetched_at_ms: crate::perps::now_ms(),
            spot_collateral: true,
        });
        publish_engine(&engine);

        let (status, body) = call(&fixture.router, "GET", "/status", None).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["running"], true);
        assert_eq!(body["guards"]["connected"], true);
        assert_eq!(body["guards"]["consecutive_errors"], 0);
        assert!(body["guards"]["last_stream_message_ms"].as_i64().unwrap() > 0);
        assert_eq!(body["latency"]["count"], 1);
        assert_eq!(body["latency"]["last_ms"], 120);
        assert!(body["mids_at_ms"].as_i64().unwrap() > 0);
        assert_eq!(body["account"]["account_value"], 5_000.0);
        assert_eq!(body["account"]["total_margin_used"], 3_000.0);
        assert_eq!(body["account"]["withdrawable"], 2_000.0);
        assert_eq!(body["account"]["spot_collateral"], true);
        assert_eq!(body["account"]["positions"][0]["coin"], "BTC");
        assert_eq!(body["account"]["positions"][0]["szi"], 0.5);
        assert_eq!(body["account"]["positions"][0]["cross"], false);
        assert_eq!(body["account"]["positions"][0]["leverage"], 10);
        assert_eq!(body["account"]["positions"][0]["liquidation_px"], 54_000.0);
        assert_eq!(body["account"]["positions"][0]["unrealized_pnl"], 500.0);
    }

    #[tokio::test]
    async fn a_new_task_is_paper_and_stored_in_its_normalised_form() {
        let fixture = start();

        let (status, body) = create(&fixture.router, &input(&ADDRESS.to_ascii_uppercase())).await;

        assert_eq!(status, StatusCode::OK);
        let task = &body["task"];
        assert!(task["id"].as_i64().unwrap() > 0);
        assert_eq!(task["name"], "top trader");
        assert_eq!(task["address"], ADDRESS);
        assert_eq!(task["coins"], json!(["BTC", "ETH", "SOL"]));
        assert_eq!(task["mode"], "paper");
        assert_eq!(task["enabled"], true);
        assert_eq!(task["margin_per_trade_usdc"], 50.0);
        assert_eq!(task["max_leverage"], 20);
        assert_eq!(task["min_source_notional_usdc"], 100.0);
        assert_eq!(task["slippage_pct"], 0.003);
        assert_eq!(task["close_slippage_pct"], 0.01);
        assert!(task["created_at_ms"].as_i64().unwrap() > 0);
        assert_eq!(task["open_positions"], 0);
        assert!(body["warning"].is_null());

        let (status, body) = call(&fixture.router, "GET", "/tasks", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["tasks"].as_array().unwrap().len(), 1);
        assert_eq!(body["tasks"][0]["address"], ADDRESS);
        assert_eq!(body["tasks"][0]["open_positions"], 0);
    }

    #[tokio::test]
    async fn a_task_without_a_name_is_called_by_its_short_address() {
        let fixture = start();

        let mut body = input(ADDRESS);
        body["name"] = json!("   ");
        let (status, body) = create(&fixture.router, &body).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["task"]["name"], short_address(ADDRESS));
    }

    #[tokio::test]
    async fn a_task_with_a_malformed_address_is_refused() {
        let fixture = start();

        for address in [
            "",
            "0x1234",
            "1234567890abcdef1234567890abcdef12345678",
            "0x1234567890abcdef1234567890abcdef1234567g",
            "0x1234567890abcdef1234567890abcdef123456789",
        ] {
            let mut body = input(ADDRESS);
            body["address"] = json!(address);
            let (status, answer) = create(&fixture.router, &body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{address}");
            assert_eq!(error_code(&answer), "INVALID_INPUT", "{address}");
            assert_eq!(error_id(&answer), "errors-perps-invalid-address", "{address}");
        }
    }

    #[tokio::test]
    async fn a_name_longer_than_sixty_characters_is_refused() {
        let fixture = start();

        let mut body = input(ADDRESS);
        body["name"] = json!("n".repeat(61));
        let (status, answer) = create(&fixture.router, &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error_id(&answer), "errors-perps-invalid-name");

        let mut body = input(ADDRESS);
        body["name"] = json!("n".repeat(60));
        let (status, answer) = create(&fixture.router, &body).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(answer["task"]["name"], "n".repeat(60));
    }

    #[tokio::test]
    async fn a_body_of_an_unknown_shape_is_a_structured_rejection() {
        let fixture = start();

        for body in [
            "{not json",
            "",
            "[]",
            r#"{"address": 5}"#,
            r#"{"address": "0x1234567890abcdef1234567890abcdef12345678", "mode": "live"}"#,
            r#"{"address": "0x1234567890abcdef1234567890abcdef12345678", "coins": ["BTC", 7]}"#,
        ] {
            let (status, answer) = call(&fixture.router, "POST", "/tasks", Some(body)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(error_code(&answer), "INVALID_INPUT", "{body}");
            assert_eq!(error_id(&answer), "errors-perps-request-rejected", "{body}");
        }

        let (status, answer) = call(&fixture.router, "POST", "/tasks", None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error_id(&answer), "errors-perps-request-rejected");

        let (status, answer) = call(
            &fixture.router,
            "POST",
            "/credentials",
            Some(&json!({"private_key": THROWAWAY_SECRET, "address": ACCOUNT}).to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error_id(&answer), "errors-perps-request-rejected");
    }

    #[tokio::test]
    async fn a_wallet_belongs_to_one_task_and_markets_may_be_shared() {
        let fixture = start();
        assert_eq!(create(&fixture.router, &input(ADDRESS)).await.0, StatusCode::OK);

        let (status, answer) = create(&fixture.router, &input(&ADDRESS.to_ascii_uppercase())).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error_code(&answer), "CONFLICT");
        assert_eq!(error_id(&answer), "errors-perps-duplicate-address");

        let mut other = input(OTHER_ADDRESS);
        other["coins"] = json!(["DOGE", "XRP"]);
        let (status, answer) = create(&fixture.router, &other).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(answer["task"]["coins"], json!(["DOGE", "XRP"]));

        // The first task watches BTC, ETH and SOL: a second wallet may watch them too.
        let mut shared = input(THIRD_ADDRESS);
        shared["coins"] = json!(["SOL", "BTC"]);
        let (status, answer) = create(&fixture.router, &shared).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(answer["task"]["coins"], json!(["SOL", "BTC"]));
    }

    #[tokio::test]
    async fn market_names_must_be_plain_and_at_least_one() {
        let fixture = start();

        for coins in [
            json!(["BTC:PERP"]),
            json!(["@1"]),
            json!(["BTC-PERP"]),
            json!(["BTC PERP"]),
            json!(["TOOLONGMARKETNAME"]),
        ] {
            let mut body = input(ADDRESS);
            body["coins"] = coins.clone();
            let (status, answer) = create(&fixture.router, &body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{coins}");
            assert_eq!(error_code(&answer), "INVALID_INPUT", "{coins}");
            assert_eq!(error_id(&answer), "errors-perps-invalid-market", "{coins}");
        }

        for coins in [json!([]), json!(["", "  "])] {
            let mut body = input(ADDRESS);
            body["coins"] = coins.clone();
            let (status, answer) = create(&fixture.router, &body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{coins}");
            assert_eq!(error_id(&answer), "errors-perps-no-markets", "{coins}");
        }
    }

    #[tokio::test]
    async fn margin_leverage_slippage_and_source_volume_are_checked() {
        let fixture = start();

        for (field, value, id) in [
            ("margin_per_trade_usdc", json!(9.0), "errors-perps-invalid-margin"),
            ("margin_per_trade_usdc", json!(300.01), "errors-perps-invalid-margin"),
            ("margin_per_trade_usdc", json!(100_001.0), "errors-perps-invalid-margin"),
            ("max_leverage", json!(0), "errors-perps-invalid-leverage"),
            ("max_leverage", json!(21), "errors-perps-invalid-leverage"),
            ("slippage_pct", json!(0.0), "errors-perps-invalid-slippage"),
            ("slippage_pct", json!(0.06), "errors-perps-invalid-slippage"),
            ("close_slippage_pct", json!(0.0), "errors-perps-invalid-slippage"),
            ("close_slippage_pct", json!(0.11), "errors-perps-invalid-slippage"),
            ("min_source_notional_usdc", json!(-1.0), "errors-perps-invalid-min-notional"),
            ("min_source_notional_usdc", json!(1_000_001.0), "errors-perps-invalid-min-notional"),
        ] {
            let mut body = input(ADDRESS);
            body[field] = value.clone();
            let (status, answer) = create(&fixture.router, &body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{field} {value}");
            assert_eq!(error_code(&answer), "INVALID_INPUT", "{field} {value}");
            assert_eq!(error_id(&answer), id, "{field} {value}");
        }

        // The edges count.
        let mut body = input(ADDRESS);
        body["margin_per_trade_usdc"] = json!(300.0);
        body["max_leverage"] = json!(20);
        body["slippage_pct"] = json!(0.05);
        body["close_slippage_pct"] = json!(0.1);
        body["min_source_notional_usdc"] = json!(0.0);
        let (status, answer) = create(&fixture.router, &body).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(answer["task"]["margin_per_trade_usdc"], 300.0);
    }

    #[tokio::test]
    async fn the_task_limit_is_enforced() {
        let fixture = start();

        for index in 0..20 {
            let mut body = input(&format!("0x{index:040x}"));
            body["coins"] = json!([format!("M{index}")]);
            let (status, _) = create(&fixture.router, &body).await;
            assert_eq!(status, StatusCode::OK, "task {index}");
        }

        let (status, answer) = create(&fixture.router, &input(OTHER_ADDRESS)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error_code(&answer), "TASK_LIMIT");
        assert_eq!(error_id(&answer), "errors-perps-task-limit");
    }

    #[tokio::test]
    async fn a_task_is_read_changed_and_deleted() {
        let fixture = start();
        let id = create_one(&fixture.router).await;
        let uri = format!("/tasks/{id}");

        let (status, body) = call(&fixture.router, "GET", &uri, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["task"]["id"], id);
        assert!(body["warning"].is_null());

        let patch = json!({
            "name": "whale",
            "margin_per_trade_usdc": 75.0,
            "max_leverage": 5,
            "min_source_notional_usdc": 250.0,
            "slippage_pct": 0.005,
            "close_slippage_pct": 0.02,
        });
        let (status, body) = call(&fixture.router, "PATCH", &uri, Some(&patch.to_string())).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["task"]["name"], "whale");
        assert_eq!(body["task"]["margin_per_trade_usdc"], 75.0);
        assert_eq!(body["task"]["max_leverage"], 5);
        assert_eq!(body["task"]["min_source_notional_usdc"], 250.0);
        assert_eq!(body["task"]["slippage_pct"], 0.005);
        assert_eq!(body["task"]["close_slippage_pct"], 0.02);
        assert_eq!(body["task"]["address"], ADDRESS);
        assert_eq!(body["task"]["mode"], "paper");
        assert!(body["warning"].is_null());

        // The mode is never part of a patch.
        let (status, answer) =
            call(&fixture.router, "PATCH", &uri, Some(&json!({"mode": "live"}).to_string())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error_id(&answer), "errors-perps-request-rejected");

        let (status, body) = call(&fixture.router, "DELETE", &uri, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["deleted"], true);

        let (status, answer) = call(&fixture.router, "GET", &uri, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(error_code(&answer), "NOT_FOUND");
        assert_eq!(error_id(&answer), "errors-perps-task-not-found");

        let (status, answer) =
            call(&fixture.router, "PATCH", &uri, Some(&json!({"enabled": false}).to_string())).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(error_id(&answer), "errors-perps-task-not-found");

        let (status, answer) = call(&fixture.router, "DELETE", &uri, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(error_id(&answer), "errors-perps-task-not-found");

        let (status, answer) = call(
            &fixture.router,
            "POST",
            &format!("/tasks/{id}/mode"),
            Some(&json!({"mode": "paper"}).to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(error_id(&answer), "errors-perps-task-not-found");
    }

    #[tokio::test]
    async fn a_task_with_open_positions_keeps_its_wallet_and_markets_and_is_not_deleted() {
        let fixture = start();
        let id = create_one(&fixture.router).await;
        let uri = format!("/tasks/{id}");
        open_position(id, TradingMode::Paper).await;

        for patch in [
            json!({"address": OTHER_ADDRESS}),
            json!({"coins": ["SOL"]}),
            json!({"coins": ["BTC", "ETH", "SOL", "DOGE"]}),
        ] {
            let (status, answer) =
                call(&fixture.router, "PATCH", &uri, Some(&patch.to_string())).await;
            assert_eq!(status, StatusCode::CONFLICT, "{patch}");
            assert_eq!(error_code(&answer), "OPEN_POSITIONS", "{patch}");
            assert_eq!(error_id(&answer), "errors-perps-open-positions", "{patch}");
        }

        // A different order of the same markets is not a change of the markets.
        let (status, body) = call(
            &fixture.router,
            "PATCH",
            &uri,
            Some(&json!({"coins": ["SOL", "BTC", "ETH"]}).to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["task"]["coins"], json!(["SOL", "BTC", "ETH"]));
        assert_eq!(body["task"]["open_positions"], 1);

        let mode = json!({"mode": "live", "confirmation": PERPS_LIVE_CONFIRMATION});
        let (status, answer) = call(
            &fixture.router,
            "POST",
            &format!("/tasks/{id}/mode"),
            Some(&mode.to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error_code(&answer), "OPEN_POSITIONS");
        assert_eq!(error_id(&answer), "errors-perps-open-positions");

        // Pausing is allowed, and the positions stay open.
        let (status, body) = call(
            &fixture.router,
            "PATCH",
            &uri,
            Some(&json!({"enabled": false}).to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["task"]["enabled"], false);
        assert_eq!(body["task"]["open_positions"], 1);
        assert_eq!(body["warning"], "open_positions");

        let (status, answer) = call(&fixture.router, "DELETE", &uri, None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error_code(&answer), "OPEN_POSITIONS");
        assert_eq!(error_id(&answer), "errors-perps-open-positions");
    }

    #[tokio::test]
    async fn arming_live_needs_the_phrase_and_a_ready_module() {
        let fixture = start();
        let id = create_one(&fixture.router).await;
        let uri = format!("/tasks/{id}/mode");

        for body in [
            json!({"mode": "live"}),
            json!({"mode": "live", "confirmation": "yes"}),
            json!({"mode": "live", "confirmation": "arm live perps copy"}),
            json!({"mode": "live", "confirmation": "ARM LIVE PERPS COPY "}),
        ] {
            let (status, answer) = call(&fixture.router, "POST", &uri, Some(&body.to_string())).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(error_code(&answer), "LIVE_CONFIRMATION_REQUIRED", "{body}");
            assert_eq!(
                error_id(&answer),
                "errors-perps-live-confirmation-required",
                "{body}"
            );
        }

        // The phrase is right, but the module is switched off.
        let body = json!({"mode": "live", "confirmation": PERPS_LIVE_CONFIRMATION});
        let (status, answer) = call(&fixture.router, "POST", &uri, Some(&body.to_string())).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error_code(&answer), "LIVE_UNAVAILABLE");
        assert_eq!(error_id(&answer), "errors-perps-live-unavailable");

        let (_, answer) = call(&fixture.router, "GET", &format!("/tasks/{id}"), None).await;
        assert_eq!(answer["task"]["mode"], "paper");

        // The same phrase does not arm anything when the mode is not live.
        let body = json!({"mode": "paper", "confirmation": PERPS_LIVE_CONFIRMATION});
        let (status, answer) = call(&fixture.router, "POST", &uri, Some(&body.to_string())).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(answer["task"]["mode"], "paper");
    }

    #[tokio::test]
    async fn a_paused_task_cannot_change_its_mode_but_may_stay_in_it() {
        let fixture = start();
        let id = create_one(&fixture.router).await;
        let uri = format!("/tasks/{id}");
        let (status, _) = call(
            &fixture.router,
            "PATCH",
            &uri,
            Some(&json!({"enabled": false}).to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let body = json!({"mode": "live", "confirmation": PERPS_LIVE_CONFIRMATION});
        let (status, answer) = call(
            &fixture.router,
            "POST",
            &format!("/tasks/{id}/mode"),
            Some(&body.to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error_code(&answer), "CONFLICT");
        assert_eq!(error_id(&answer), "errors-perps-task-paused");

        let body = json!({"mode": "paper"});
        let (status, answer) = call(
            &fixture.router,
            "POST",
            &format!("/tasks/{id}/mode"),
            Some(&body.to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(answer["task"]["mode"], "paper");
        assert_eq!(answer["task"]["enabled"], false);
    }

    #[tokio::test]
    async fn a_live_task_goes_back_to_paper_without_a_phrase_and_must_be_paused_before_deletion() {
        let fixture = start();
        let task = live_task(true).await;
        let uri = format!("/tasks/{}", task.id);

        let (status, answer) = call(&fixture.router, "DELETE", &uri, None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error_code(&answer), "TASK_LIVE");
        assert_eq!(error_id(&answer), "errors-perps-task-live");

        let (status, body) = call(
            &fixture.router,
            "POST",
            &format!("/tasks/{}/mode", task.id),
            Some(&json!({"mode": "paper"}).to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["task"]["mode"], "paper");
        assert_eq!(body["task"]["enabled"], true);

        let (status, body) = call(&fixture.router, "DELETE", &uri, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["deleted"], true);
    }

    /// A fill of our own book, as the executor would have recorded it.
    async fn our_fill(task_id: i64, mode: TradingMode, at_ms: i64) {
        open_book()
            .expect("book")
            .record_fill(OurFill {
                id: 0,
                task_id,
                position_id: 0,
                coin: "BTC".to_string(),
                side: OrderSide::Buy,
                size: 0.00833,
                price: 60_000.0,
                fee_usdc: 0.22,
                realized_pnl_usdc: 0.0,
                reduce_only: false,
                cloid: format!("0x{at_ms:032x}"),
                oid: Some(at_ms as u64),
                mode,
                at_ms,
            })
            .await
            .expect("fill");
    }

    #[tokio::test]
    async fn fills_and_signals_are_listed_newest_first() {
        let fixture = start();
        let paper = create_one(&fixture.router).await;
        let live = live_task(true).await;
        let book = open_book().expect("book");
        for (task_id, mode, at_ms) in [
            (paper, TradingMode::Paper, 1_000),
            (live.id, TradingMode::Live, 2_000),
            (paper, TradingMode::Paper, 3_000),
        ] {
            our_fill(task_id, mode, at_ms).await;
        }

        let (status, body) = call(&fixture.router, "GET", "/fills", None).await;
        assert_eq!(status, StatusCode::OK);
        let fills = body["fills"].as_array().expect("fills");
        assert_eq!(fills.len(), 3);
        assert_eq!(fills[0]["at_ms"], 3_000);
        assert_eq!(fills[1]["at_ms"], 2_000);
        assert_eq!(fills[2]["at_ms"], 1_000);
        assert!(fills[0]["id"].as_i64().expect("id") > fills[1]["id"].as_i64().expect("id"));
        assert_eq!(fills[0]["task_id"], paper);
        assert_eq!(fills[0]["position_id"], 0);
        assert_eq!(fills[0]["coin"], "BTC");
        assert_eq!(fills[0]["side"], "buy");
        assert_eq!(fills[0]["size"], 0.00833);
        assert_eq!(fills[0]["price"], 60_000.0);
        assert_eq!(fills[0]["fee_usdc"], 0.22);
        assert_eq!(fills[0]["realized_pnl_usdc"], 0.0);
        assert_eq!(fills[0]["reduce_only"], false);
        assert_eq!(fills[0]["cloid"], format!("0x{:032x}", 3_000));
        assert_eq!(fills[0]["oid"], 3_000);
        assert_eq!(fills[0]["mode"], "paper");

        let (_, body) = call(&fixture.router, "GET", "/fills?mode=live", None).await;
        assert_eq!(body["fills"].as_array().expect("fills").len(), 1);
        assert_eq!(body["fills"][0]["mode"], "live");
        assert_eq!(body["fills"][0]["task_id"], live.id);

        let (_, body) = call(&fixture.router, "GET", "/fills?mode=paper&limit=1", None).await;
        assert_eq!(body["fills"].as_array().expect("fills").len(), 1);
        assert_eq!(body["fills"][0]["at_ms"], 3_000);

        let first = book
            .claim_signal(NewSignal {
                task_id: paper,
                address: ADDRESS.to_string(),
                tid: 1,
                coin: "BTC".to_string(),
                kind: SignalKind::Open,
                px: 60_000.0,
                sz: 0.5,
                time_ms: 1_000,
            })
            .await
            .expect("claim")
            .expect("claimed");
        book.finish_signal(first, "opened", None).await.expect("finish");
        let second = book
            .claim_signal(NewSignal {
                task_id: live.id,
                address: ADDRESS.to_string(),
                tid: 2,
                coin: "SOL".to_string(),
                kind: SignalKind::Close,
                px: 58.0,
                sz: 10.0,
                time_ms: 2_000,
            })
            .await
            .expect("claim")
            .expect("claimed");
        book.finish_signal(
            second,
            "skipped",
            Some(&format!("the source {ADDRESS} is not watched")),
        )
        .await
        .expect("finish");

        let (status, body) = call(&fixture.router, "GET", "/signals", None).await;
        assert_eq!(status, StatusCode::OK);
        let signals = body["signals"].as_array().expect("signals");
        assert_eq!(signals.len(), 2);
        assert_eq!(signals[0]["id"], second);
        assert_eq!(signals[0]["task_id"], live.id);
        assert_eq!(signals[0]["address"], ADDRESS);
        assert_eq!(signals[0]["tid"], 2);
        assert_eq!(signals[0]["coin"], "SOL");
        assert_eq!(signals[0]["kind"], "close");
        assert_eq!(signals[0]["px"], 58.0);
        assert_eq!(signals[0]["sz"], 10.0);
        assert_eq!(signals[0]["time_ms"], 2_000);
        assert!(signals[0]["claimed_at_ms"].as_i64().expect("claimed at") > 0);
        assert_eq!(signals[0]["outcome"], "skipped");
        // The address of a wallet never comes back in a detail.
        assert_eq!(signals[0]["detail"], "the source 0x… is not watched");

        assert_eq!(signals[1]["id"], first);
        assert_eq!(signals[1]["kind"], "open");
        assert_eq!(signals[1]["outcome"], "opened");
        assert!(signals[1]["detail"].is_null());

        let (_, body) = call(&fixture.router, "GET", "/signals?mode=paper", None).await;
        assert_eq!(body["signals"].as_array().expect("signals").len(), 1);
        assert_eq!(body["signals"][0]["tid"], 1);

        let (_, body) = call(&fixture.router, "GET", "/signals?mode=live&limit=1", None).await;
        assert_eq!(body["signals"].as_array().expect("signals").len(), 1);
        assert_eq!(body["signals"][0]["tid"], 2);
    }

    #[tokio::test]
    async fn an_open_position_is_valued_at_the_current_mark() {
        let fixture = start();
        let task = create_one(&fixture.router).await;
        let position = open_position(task, TradingMode::Paper).await;

        // Without a running module there is no price to value the position at.
        let (status, body) = call(&fixture.router, "GET", "/positions", None).await;
        assert_eq!(status, StatusCode::OK);
        let listed = &body["positions"][0];
        assert_eq!(listed["id"], position.id);
        assert_eq!(listed["task_id"], task);
        assert_eq!(listed["coin"], "BTC");
        assert_eq!(listed["side"], "long");
        assert_eq!(listed["size"], 0.00833);
        assert_eq!(listed["entry_px"], 60_000.0);
        assert_eq!(listed["leverage"], 10);
        assert_eq!(listed["margin_usdc"], 50.0);
        assert_eq!(listed["mode"], "paper");
        assert_eq!(listed["status"], "open");
        assert!(listed["close_reason"].is_null());
        assert_eq!(listed["opened_at_ms"], 1_700_000_000_000_i64);
        assert!(listed["closed_at_ms"].is_null());
        assert_eq!(listed["source_tid"], 42);
        assert!(listed["mark_px"].is_null());
        assert!(listed["unrealized_pnl_usdc"].is_null());
        assert!(listed["notional_usdc"].is_null());

        publish_engine(&engine(None));

        let (_, body) = call(&fixture.router, "GET", "/positions", None).await;
        let listed = &body["positions"][0];
        assert_eq!(listed["mark_px"], 61_000.0);
        assert!((listed["notional_usdc"].as_f64().expect("notional") - 508.13).abs() < 1e-6);
        assert!((listed["unrealized_pnl_usdc"].as_f64().expect("pnl") - 8.33).abs() < 1e-6);

        let (_, body) = call(&fixture.router, "GET", "/positions?mode=live", None).await;
        assert_eq!(body["positions"].as_array().expect("positions").len(), 0);
        let (_, body) = call(&fixture.router, "GET", "/positions?mode=paper", None).await;
        assert_eq!(body["positions"].as_array().expect("positions").len(), 1);
    }

    #[tokio::test]
    async fn a_malformed_list_query_is_a_structured_rejection() {
        let fixture = start();
        let task = create_one(&fixture.router).await;
        our_fill(task, TradingMode::Paper, 1_000).await;
        our_fill(task, TradingMode::Paper, 2_000).await;

        for uri in [
            "/fills?mode=foo",
            "/fills?limit=abc",
            "/fills?limit=-1",
            "/fills?limit=1.5",
            "/positions?mode=paper&limit=-1",
            "/signals?limit=99999999999999999999",
        ] {
            let (status, answer) = call(&fixture.router, "GET", uri, None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
            assert_eq!(error_code(&answer), "INVALID_INPUT", "{uri}");
            assert_eq!(error_id(&answer), "errors-perps-request-rejected", "{uri}");
        }

        // The limit is kept between 1 and 500.
        let (status, body) = call(&fixture.router, "GET", "/fills?limit=0", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["fills"].as_array().expect("fills").len(), 1);
        let (_, body) = call(&fixture.router, "GET", "/fills?limit=9999", None).await;
        assert_eq!(body["fills"].as_array().expect("fills").len(), 2);
    }

    #[tokio::test]
    async fn closing_a_position_that_does_not_exist_or_is_closed_is_a_not_found() {
        let fixture = start();
        let task = create_one(&fixture.router).await;
        let position = open_position(task, TradingMode::Paper).await;
        let mut closed = position.clone();
        closed.status = PositionStatus::Closed;
        closed.size = 0.0;
        closed.closed_at_ms = Some(crate::perps::now_ms());
        assert!(
            open_book()
                .expect("book")
                .update_position(closed)
                .await
                .expect("update")
        );

        for id in [position.id, 999_999] {
            let (status, answer) =
                call(&fixture.router, "POST", &format!("/positions/{id}/close"), None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{id}");
            assert_eq!(error_code(&answer), "NOT_FOUND", "{id}");
            assert_eq!(error_id(&answer), "errors-perps-position-not-found", "{id}");
        }
    }

    #[tokio::test]
    async fn a_malformed_id_is_a_structured_rejection() {
        let fixture = start();
        let _ = create_one(&fixture.router).await;

        for (method, uri) in [
            ("GET", "/tasks/abc"),
            ("PATCH", "/tasks/abc"),
            ("DELETE", "/tasks/abc"),
            ("POST", "/tasks/abc/mode"),
            ("POST", "/positions/abc/close"),
        ] {
            let (status, answer) = call(&fixture.router, method, uri, None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {uri}");
            assert_eq!(error_code(&answer), "INVALID_INPUT", "{method} {uri}");
            assert_eq!(error_id(&answer), "errors-perps-request-rejected", "{method} {uri}");
        }
    }

    #[tokio::test]
    async fn closing_by_hand_needs_a_running_module() {
        let fixture = start();
        let task = create_one(&fixture.router).await;
        let position = open_position(task, TradingMode::Paper).await;

        let (status, answer) =
            call(&fixture.router, "POST", &format!("/positions/{}/close", position.id), None).await;

        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error_code(&answer), "SERVICE_UNAVAILABLE");
        assert_eq!(error_id(&answer), "errors-perps-engine-unavailable");

        let stored = open_book()
            .expect("book")
            .get_position(position.id)
            .await
            .expect("read")
            .expect("position");
        assert_eq!(stored.status, PositionStatus::Open);
        assert!(stored.close_reason.is_none());
    }

    #[tokio::test]
    async fn a_paper_position_is_closed_by_hand_at_the_current_mark() {
        let fixture = start();
        let task = create_one(&fixture.router).await;
        let position = open_position(task, TradingMode::Paper).await;
        publish_engine(&engine(None));

        let (status, body) =
            call(&fixture.router, "POST", &format!("/positions/{}/close", position.id), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["closed"], true);

        let book = open_book().expect("book");
        let stored = book
            .get_position(position.id)
            .await
            .expect("read")
            .expect("position");
        assert_eq!(stored.status, PositionStatus::Closed);
        assert_eq!(stored.close_reason.as_deref(), Some("manual"));
        assert_eq!(stored.size, 0.0);
        assert!(stored.closed_at_ms.is_some());

        let fills = book.fills(10).await.expect("fills");
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].task_id, task);
        assert_eq!(fills[0].position_id, position.id);
        assert_eq!(fills[0].side, OrderSide::Sell);
        assert_eq!(fills[0].size, 0.00833);
        assert_eq!(fills[0].price, 61_000.0);
        assert_eq!(fills[0].oid, None);
        assert!(fills[0].reduce_only);
        assert!((fills[0].realized_pnl_usdc - 8.33).abs() < 1e-9);

        let (_, body) = call(&fixture.router, "GET", "/positions", None).await;
        assert_eq!(body["positions"].as_array().expect("positions").len(), 0);
    }

    #[tokio::test]
    async fn a_live_position_is_closed_by_hand_with_one_reduce_only_order() {
        let fixture = start();
        let task = live_task_on("BTC", true).await;
        let position = open_position(task.id, TradingMode::Live).await;
        let exchange = FakeExchange::new(false);
        publish_engine(&engine(Some(exchange.clone())));

        let (status, body) =
            call(&fixture.router, "POST", &format!("/positions/{}/close", position.id), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["closed"], true);

        let orders = exchange.orders();
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].coin, "BTC");
        assert_eq!(orders[0].asset, 0);
        assert_eq!(orders[0].side, OrderSide::Sell);
        assert_eq!(orders[0].size, 0.00833);
        assert!((orders[0].price - 60_390.0).abs() < 1e-6);
        assert!(orders[0].reduce_only);
        assert!(orders[0].cloid.starts_with("0x"));

        let book = open_book().expect("book");
        let stored = book
            .get_position(position.id)
            .await
            .expect("read")
            .expect("position");
        assert_eq!(stored.status, PositionStatus::Closed);
        assert_eq!(stored.close_reason.as_deref(), Some("manual"));
        let fills = book.fills(10).await.expect("fills");
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].mode, TradingMode::Live);
        assert_eq!(fills[0].side, OrderSide::Sell);
        assert_eq!(fills[0].oid, Some(7));
        assert!((fills[0].price - 60_390.0).abs() < 1e-6);
        assert!((fills[0].fee_usdc - 0.00833 * 60_390.0 * 0.00045).abs() < 1e-9);
        assert!((fills[0].realized_pnl_usdc - 3.2487).abs() < 1e-9);
    }

    #[tokio::test]
    async fn a_live_close_that_does_not_fill_stays_pending() {
        let fixture = start();
        let task = live_task_on("BTC", true).await;
        let position = open_position(task.id, TradingMode::Live).await;
        let exchange = FakeExchange::new(true);
        publish_engine(&engine(Some(exchange.clone())));

        let (status, body) =
            call(&fixture.router, "POST", &format!("/positions/{}/close", position.id), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["closed"], false);

        // The first order and five more attempts.
        let orders = exchange.orders();
        assert_eq!(orders.len(), 6);
        assert!(orders.iter().all(|order| order.reduce_only
            && order.side == OrderSide::Sell
            && order.size == 0.00833
            && (order.price - 60_390.0).abs() < 1e-6));

        let book = open_book().expect("book");
        let stored = book
            .get_position(position.id)
            .await
            .expect("read")
            .expect("position");
        assert_eq!(stored.status, PositionStatus::Closing);
        assert_eq!(stored.close_reason.as_deref(), Some("manual"));
        assert_eq!(stored.size, 0.00833);
        assert!(book.fills(10).await.expect("fills").is_empty());

        // It is still listed, and can be closed again.
        let (_, body) = call(&fixture.router, "GET", "/positions", None).await;
        assert_eq!(body["positions"][0]["status"], "closing");
        assert_eq!(body["positions"][0]["close_reason"], "manual");
    }

    #[tokio::test]
    async fn a_live_close_without_an_api_wallet_fails() {
        let fixture = start();
        let task = live_task_on("BTC", true).await;
        let position = open_position(task.id, TradingMode::Live).await;
        publish_engine(&engine(None));

        let (status, answer) =
            call(&fixture.router, "POST", &format!("/positions/{}/close", position.id), None).await;

        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(error_code(&answer), "UPSTREAM_ERROR");
        assert_eq!(error_id(&answer), "errors-perps-close-failed");
        assert_eq!(answer["error"]["details"], "no API wallet is stored");

        let stored = open_book()
            .expect("book")
            .get_position(position.id)
            .await
            .expect("read")
            .expect("position");
        assert_eq!(stored.status, PositionStatus::Open);
        assert!(stored.close_reason.is_none());
    }

    #[tokio::test]
    async fn the_api_wallet_is_stored_encrypted_and_never_returned() {
        let fixture = start();
        let engine = engine(None);
        publish_engine(&engine);
        let signer = AgentSigner::from_hex(THROWAWAY_SECRET).expect("signer");
        let address = signer.address_hex();
        let digits = &THROWAWAY_SECRET[2..];

        let (status, text) = send(
            &fixture.router,
            "POST",
            "/credentials",
            Some(&json!({ "private_key": THROWAWAY_SECRET }).to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body: Value = serde_json::from_str(&text).expect("json");
        assert_eq!(body["stored"], true);
        assert_eq!(body["address_masked"], short_address(&address));
        // Neither the key nor the address of the wallet comes back.
        assert!(!text.to_ascii_lowercase().contains(digits));
        assert!(!text.to_ascii_lowercase().contains(&address));

        let stored = open_book()
            .expect("book")
            .load_agent()
            .await
            .expect("load")
            .expect("stored");
        assert_eq!(stored.address, address);
        assert!(stored.stored_at_ms > 0);
        assert!(!stored.ciphertext.to_ascii_lowercase().contains(digits));
        assert!(!stored.nonce.to_ascii_lowercase().contains(digits));
        let sealed = crate::secure_storage::EncryptedData {
            ciphertext: stored.ciphertext.clone(),
            nonce: stored.nonce.clone(),
        };
        let opened = crate::secure_storage::decrypt_private_key(&sealed).expect("decrypt");
        assert_eq!(opened.as_str(), THROWAWAY_SECRET);

        // The running module signs with it from now on.
        assert!(engine.exchange().is_some());

        let (_, body) = call(&fixture.router, "GET", "/status", None).await;
        assert_eq!(body["api_wallet"]["stored"], true);
        assert_eq!(body["api_wallet"]["address_masked"], short_address(&address));
        assert_eq!(body["api_wallet"]["stored_at_ms"], stored.stored_at_ms);
    }

    #[tokio::test]
    async fn a_malformed_api_wallet_key_is_refused() {
        let fixture = start();

        for key in [
            String::new(),
            "0x1".to_string(),
            THROWAWAY_SECRET[2..].to_string(),
            format!("0xzz{}", "0".repeat(62)),
            format!("0x{}", "0".repeat(63)),
            format!("0x{}1", "0".repeat(64)),
            format!("0x{}", "0".repeat(64)),
        ] {
            let (status, answer) = call(
                &fixture.router,
                "POST",
                "/credentials",
                Some(&json!({ "private_key": key }).to_string()),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{key}");
            assert_eq!(error_code(&answer), "INVALID_INPUT", "{key}");
            assert_eq!(error_id(&answer), "errors-perps-invalid-key", "{key}");
        }

        // A body without a key is not a key either.
        let (status, answer) = call(&fixture.router, "POST", "/credentials", Some("{}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error_id(&answer), "errors-perps-request-rejected");

        assert!(
            open_book()
                .expect("book")
                .load_agent()
                .await
                .expect("load")
                .is_none()
        );
    }

    #[tokio::test]
    async fn the_api_wallet_can_be_removed() {
        let fixture = start();
        let engine = engine(None);
        publish_engine(&engine);
        let (status, _) = call(
            &fixture.router,
            "POST",
            "/credentials",
            Some(&json!({ "private_key": THROWAWAY_SECRET }).to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(engine.exchange().is_some());

        let (status, body) = call(&fixture.router, "DELETE", "/credentials", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["removed"], true);
        assert!(engine.exchange().is_none());
        assert!(
            open_book()
                .expect("book")
                .load_agent()
                .await
                .expect("load")
                .is_none()
        );

        let (status, body) = call(&fixture.router, "DELETE", "/credentials", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["removed"], false);
    }

    #[tokio::test]
    async fn the_api_wallet_is_locked_while_a_live_task_is_enabled() {
        let fixture = start();
        let task = live_task(true).await;
        let key = json!({ "private_key": THROWAWAY_SECRET }).to_string();

        for (method, body) in [("POST", Some(key.as_str())), ("DELETE", None)] {
            let (status, answer) = call(&fixture.router, method, "/credentials", body).await;
            assert_eq!(status, StatusCode::CONFLICT, "{method}");
            assert_eq!(error_code(&answer), "TASK_LIVE", "{method}");
            assert_eq!(error_id(&answer), "errors-perps-task-live-wallet", "{method}");
        }
        assert!(
            open_book()
                .expect("book")
                .load_agent()
                .await
                .expect("load")
                .is_none()
        );

        // Paused, the task no longer holds the wallet.
        let (status, _) = call(
            &fixture.router,
            "PATCH",
            &format!("/tasks/{}", task.id),
            Some(&json!({ "enabled": false }).to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, answer) = call(&fixture.router, "POST", "/credentials", Some(&key)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(answer["stored"], true);
        let (status, answer) = call(&fixture.router, "DELETE", "/credentials", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(answer["removed"], true);
    }

    #[tokio::test]
    async fn writes_need_a_completed_setup() {
        let fixture = start();
        let task = create_one(&fixture.router).await;
        let position = open_position(task, TradingMode::Paper).await;
        publish_engine(&engine(None));
        crate::global::INITIALIZATION_COMPLETE.store(false, Ordering::SeqCst);

        let task_uri = format!("/tasks/{task}");
        let mode_uri = format!("/tasks/{task}/mode");
        let close_uri = format!("/positions/{}/close", position.id);
        let new_task = json!({ "address": OTHER_ADDRESS }).to_string();
        let pause = json!({ "enabled": false }).to_string();
        let paper = json!({ "mode": "paper" }).to_string();
        let key = json!({ "private_key": THROWAWAY_SECRET }).to_string();
        for (method, uri, body) in [
            ("POST", "/tasks", Some(new_task.as_str())),
            ("PATCH", task_uri.as_str(), Some(pause.as_str())),
            ("DELETE", task_uri.as_str(), None),
            ("POST", mode_uri.as_str(), Some(paper.as_str())),
            ("POST", close_uri.as_str(), None),
            ("POST", "/credentials", Some(key.as_str())),
            ("DELETE", "/credentials", None),
        ] {
            let (status, answer) = call(&fixture.router, method, uri, body).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{method} {uri}");
            assert_eq!(error_code(&answer), "INITIALIZATION_REQUIRED", "{method} {uri}");
        }

        // Reads still work, and nothing was written.
        let (status, body) = call(&fixture.router, "GET", "/tasks", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["tasks"][0]["enabled"], true);
        assert_eq!(body["tasks"][0]["open_positions"], 1);
        let (status, body) = call(&fixture.router, "GET", "/positions", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["positions"][0]["status"], "open");
        let (status, body) = call(&fixture.router, "GET", "/status", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["api_wallet"]["stored"], false);
    }

    #[test]
    fn live_trading_needs_the_module_an_account_and_an_api_wallet() {
        let ready = PerpsConfig {
            enabled: true,
            account_address: ACCOUNT.to_string(),
            ..PerpsConfig::default()
        };

        assert_eq!(live_block(&ready, true), None);
        assert_eq!(live_block(&ready, false), Some(LiveBlock::NoApiWallet));
        assert_eq!(
            live_block(&PerpsConfig::default(), true),
            Some(LiveBlock::ModuleDisabled)
        );
        assert_eq!(
            live_block(&PerpsConfig::default(), false),
            Some(LiveBlock::ModuleDisabled)
        );
        for account in ["", "0x1234", "not an address"] {
            let config = PerpsConfig {
                account_address: account.to_string(),
                ..ready.clone()
            };
            assert_eq!(live_block(&config, true), Some(LiveBlock::NoAccount), "{account}");
        }
    }

    #[test]
    fn a_mode_change_is_planned_before_it_is_written() {
        let task = PerpsTask {
            id: 1,
            name: "top trader".to_string(),
            address: ADDRESS.to_string(),
            coins: vec!["BTC".to_string()],
            enabled: true,
            mode: TradingMode::Paper,
            margin_per_trade_usdc: 50.0,
            max_leverage: 20,
            min_source_notional_usdc: 100.0,
            slippage_pct: 0.003,
            close_slippage_pct: 0.01,
            created_at_ms: 1,
            updated_at_ms: 1,
        };
        let ready = PerpsConfig {
            enabled: true,
            account_address: ACCOUNT.to_string(),
            ..PerpsConfig::default()
        };

        let armed = plan_mode_change(
            &task,
            TradingMode::Live,
            Some(PERPS_LIVE_CONFIRMATION),
            0,
            &ready,
            true,
        )
        .expect("armed");
        assert_eq!(
            armed,
            PerpsTask {
                mode: TradingMode::Live,
                ..task.clone()
            }
        );

        // Without the phrase nothing is armed, whatever the module looks like.
        for config in [&ready, &PerpsConfig::default()] {
            assert_eq!(
                plan_mode_change(&task, TradingMode::Live, None, 0, config, true),
                Err(ModeError::Control(ControlError::LiveConfirmationRequired))
            );
        }

        // A module that is not ready blocks the change.
        assert_eq!(
            plan_mode_change(
                &task,
                TradingMode::Live,
                Some(PERPS_LIVE_CONFIRMATION),
                0,
                &PerpsConfig::default(),
                true,
            ),
            Err(ModeError::Blocked(LiveBlock::ModuleDisabled))
        );
        assert_eq!(
            plan_mode_change(
                &task,
                TradingMode::Live,
                Some(PERPS_LIVE_CONFIRMATION),
                0,
                &ready,
                false,
            ),
            Err(ModeError::Blocked(LiveBlock::NoApiWallet))
        );

        // Back to paper is always planned.
        let live = PerpsTask {
            mode: TradingMode::Live,
            ..task.clone()
        };
        assert_eq!(
            plan_mode_change(
                &live,
                TradingMode::Paper,
                None,
                0,
                &PerpsConfig::default(),
                false,
            )
            .expect("paper"),
            PerpsTask {
                mode: TradingMode::Paper,
                ..live.clone()
            }
        );
    }
}
