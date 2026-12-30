// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Carrying out what the mirror decided: the orders to the exchange and the entries
//! in the book.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;

use crate::chains::evm::primitives::hex_encode;
use crate::trader::paper::TradingMode;

use super::actions::{
    new_cloid, parse_ok_response, parse_order_response, Action, ActionKind, ExchangeRequest,
    Grouping, OrderAction, OrderOutcome, OrderType, OrderWire, UpdateLeverageAction,
};
use super::api::HyperliquidApi;
use super::book::{OurFill, PerpsBook};
use super::mirror::Step;
use super::signer::AgentSigner;
use super::state::SharedState;
use super::types::{
    OrderSide, PerpsPosition, PerpsTask, PositionSide, PositionStatus, SourceSignal,
};
use super::wire::{float_to_wire, marketable_price, round_size_down};
use super::{now_ms, redact};

/// The taker fee of the exchange's base tier, as a share of the notional. The answer
/// to an order carries no fee, so the book records this estimate.
pub(crate) const TAKER_FEE_RATE: f64 = 0.00045;

/// How often a close that did not fill completely is ordered again.
const CLOSE_RETRIES: usize = 5;

/// Why a position is closed when its source closed it.
pub const SOURCE_CLOSE: &str = "source";

/// The decimals a remaining size is snapped to before it is compared with zero.
const SIZE_DECIMALS: u8 = 8;

/// One order for the user's own account, before it is put on the wire.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderRequest {
    pub asset: u32,
    pub coin: String,
    pub side: OrderSide,
    pub size: f64,
    pub price: f64,
    pub reduce_only: bool,
    /// The client order id that makes the order idempotent.
    pub cloid: String,
}

/// The exchange as the executor uses it.
#[async_trait]
pub trait Exchange: Send + Sync {
    /// Set the account's leverage for a market, isolated.
    async fn set_leverage(&self, asset: u32, leverage: u32) -> Result<(), String>;
    /// Send one immediate order.
    async fn place_order(&self, order: &OrderRequest) -> Result<OrderOutcome, String>;
}

/// The real exchange: signs every action with the API wallet and sends it.
pub struct LiveExecutor {
    api: HyperliquidApi,
    signer: AgentSigner,
    vault: Option<[u8; 20]>,
    last_nonce: Mutex<u64>,
}

impl LiveExecutor {
    /// An executor for `api` that signs with `signer`; `vault` is the sub-account the
    /// actions are for, if any.
    pub fn new(api: HyperliquidApi, signer: AgentSigner, vault: Option<[u8; 20]>) -> Self {
        LiveExecutor {
            api,
            signer,
            vault,
            last_nonce: Mutex::new(0),
        }
    }

    /// The nonce of the next action: milliseconds since the epoch, strictly increasing
    /// for this signer.
    pub(crate) fn next_nonce(&self) -> u64 {
        let mut last = self
            .last_nonce
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let now = u64::try_from(now_ms()).unwrap_or(0);
        let nonce = if now > *last { now } else { *last + 1 };
        *last = nonce;
        nonce
    }

    /// Sign `action` and send it to the exchange.
    async fn send(&self, action: &Action) -> Result<serde_json::Value, String> {
        let nonce = self.next_nonce();
        let signature = self
            .signer
            .sign_l1(
                action,
                nonce,
                self.vault,
                None,
                self.api.network().is_mainnet(),
            )
            .map_err(|error| error.to_string())?;
        let request = ExchangeRequest {
            action,
            nonce,
            signature,
            vault_address: self
                .vault
                .map(|address| format!("0x{}", hex_encode(&address))),
            expires_after: None,
        };
        self.api
            .exchange(&request)
            .await
            .map_err(|error| error.to_string())
    }
}

#[async_trait]
impl Exchange for LiveExecutor {
    async fn set_leverage(&self, asset: u32, leverage: u32) -> Result<(), String> {
        let action = Action::UpdateLeverage(UpdateLeverageAction {
            kind: ActionKind::UpdateLeverage,
            asset,
            is_cross: false,
            leverage,
        });
        let answer = self.send(&action).await?;
        parse_ok_response(&answer).map_err(|text| redact(&text))
    }

    async fn place_order(&self, order: &OrderRequest) -> Result<OrderOutcome, String> {
        if !order.size.is_finite()
            || order.size <= 0.0
            || !order.price.is_finite()
            || order.price <= 0.0
        {
            return Err("an order needs a positive size and price".to_string());
        }
        let action = Action::Order(OrderAction {
            kind: ActionKind::Order,
            orders: vec![OrderWire {
                a: order.asset,
                b: order.side == OrderSide::Buy,
                p: float_to_wire(order.price),
                s: float_to_wire(order.size),
                r: order.reduce_only,
                t: OrderType::ioc(),
                c: Some(order.cloid.clone()),
            }],
            grouping: Grouping::Na,
        });
        let answer = self.send(&action).await?;
        let mut outcomes = parse_order_response(&answer).map_err(|text| redact(&text))?;
        match outcomes.pop() {
            Some(OrderOutcome::Rejected(text)) => Ok(OrderOutcome::Rejected(redact(&text))),
            Some(outcome) => Ok(outcome),
            None => Err("order answer without a status".to_string()),
        }
    }
}

/// What became of the steps of one signal.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ExecutionReport {
    /// The steps that reached their goal.
    pub steps_done: usize,
    /// Size and average price of the position that was opened.
    pub opened: Option<(f64, f64)>,
    /// Size and average price of what was closed.
    pub closed: Option<(f64, f64)>,
    /// A close order did not fill completely.
    pub pending_close: bool,
    /// Why the run stopped, if it did.
    pub error: Option<String>,
}

/// Carry out `steps` on the exchange and write what they did into the book.
pub async fn run_steps(
    exchange: &dyn Exchange,
    book: &PerpsBook,
    state: &SharedState,
    task: &PerpsTask,
    signal: &SourceSignal,
    steps: &[Step],
    retry_delay: Duration,
) -> ExecutionReport {
    let mut report = ExecutionReport::default();
    if task.mode != TradingMode::Live {
        report.error = Some("a live run needs a task that is set to live".to_string());
        return report;
    }
    for step in steps {
        match step {
            Step::SetLeverage {
                asset, leverage, ..
            } => match exchange.set_leverage(*asset, *leverage).await {
                Ok(()) => report.steps_done += 1,
                Err(reason) => {
                    report.error = Some(redact(&reason));
                    return report;
                }
            },
            Step::Open {
                coin,
                asset,
                side,
                size,
                price,
                leverage,
            } => match open_position(
                exchange, book, task, signal, coin, *asset, *side, *size, *price, *leverage,
            )
            .await
            {
                Ok(opened) => {
                    report.opened = Some(opened);
                    report.steps_done += 1;
                }
                Err(reason) => {
                    report.error = Some(reason);
                    return report;
                }
            },
            Step::Close {
                coin,
                asset,
                side,
                size,
                price,
            } => match close_position(
                exchange,
                book,
                state,
                task,
                coin,
                *asset,
                *side,
                *size,
                *price,
                SOURCE_CLOSE,
                CLOSE_RETRIES,
                retry_delay,
            )
            .await
            {
                // Nothing to close.
                Ok(None) => {}
                Ok(Some(outcome)) => {
                    report.closed = outcome.closed;
                    if outcome.reached {
                        report.steps_done += 1;
                    } else {
                        report.pending_close = true;
                        report.error = outcome.error;
                        return report;
                    }
                }
                Err(reason) => {
                    report.error = Some(reason);
                    return report;
                }
            },
        }
    }
    report
}

/// Send the opening order and book what it filled.
#[allow(clippy::too_many_arguments)]
async fn open_position(
    exchange: &dyn Exchange,
    book: &PerpsBook,
    task: &PerpsTask,
    signal: &SourceSignal,
    coin: &str,
    asset: u32,
    side: OrderSide,
    size: f64,
    price: f64,
    leverage: u32,
) -> Result<(f64, f64), String> {
    if book
        .position_for_coin(coin, task.mode)
        .await
        .map_err(|error| format!("the book could not be read: {error}"))?
        .is_some()
    {
        return Err(format!("{coin} already has an open position"));
    }
    let order = OrderRequest {
        asset,
        coin: coin.to_string(),
        side,
        size,
        price,
        reduce_only: false,
        cloid: new_cloid(),
    };
    let (total_sz, avg_px, oid) = match exchange
        .place_order(&order)
        .await
        .map_err(|reason| redact(&reason))?
    {
        OrderOutcome::Filled {
            total_sz,
            avg_px,
            oid,
        } => (total_sz, avg_px, oid),
        OrderOutcome::Resting { .. } => {
            return Err("the opening order was not filled at once".to_string())
        }
        OrderOutcome::Rejected(reason) => return Err(redact(&reason)),
    };
    book_opening(
        book,
        task,
        signal,
        coin,
        side,
        total_sz,
        avg_px,
        leverage,
        order.cloid,
        Some(oid),
        now_ms(),
    )
    .await?;
    Ok((total_sz, avg_px))
}

/// Write an opening fill into the book: the position and the fill it came from.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn book_opening(
    book: &PerpsBook,
    task: &PerpsTask,
    signal: &SourceSignal,
    coin: &str,
    side: OrderSide,
    total_sz: f64,
    avg_px: f64,
    leverage: u32,
    cloid: String,
    oid: Option<u64>,
    at_ms: i64,
) -> Result<PerpsPosition, String> {
    let no_fill = "the exchange reported a fill without a size or a price";
    if !total_sz.is_finite() || total_sz <= 0.0 || !avg_px.is_finite() || avg_px <= 0.0 {
        return Err(no_fill.to_string());
    }
    let Some(position_side) = PositionSide::from_signed(side.sign() * total_sz) else {
        return Err(no_fill.to_string());
    };
    let leverage = leverage.max(1);
    let position = book
        .insert_position(PerpsPosition {
            id: 0,
            task_id: task.id,
            coin: coin.to_string(),
            side: position_side,
            size: total_sz,
            entry_px: avg_px,
            leverage,
            margin_usdc: total_sz * avg_px / f64::from(leverage),
            mode: task.mode,
            status: PositionStatus::Open,
            close_reason: None,
            opened_at_ms: at_ms,
            closed_at_ms: None,
            source_tid: signal.fill.tid,
        })
        .await
        .map_err(|error| format!("the opening fill could not be booked: {error}"))?;
    book.record_fill(OurFill {
        id: 0,
        task_id: task.id,
        position_id: position.id,
        coin: coin.to_string(),
        side,
        size: total_sz,
        price: avg_px,
        fee_usdc: total_sz * avg_px * TAKER_FEE_RATE,
        realized_pnl_usdc: 0.0,
        reduce_only: false,
        cloid,
        oid,
        mode: task.mode,
        at_ms,
    })
    .await
    .map_err(|error| format!("the opening fill could not be recorded: {error}"))?;
    Ok(position)
}

/// Write a closing fill into the book: the fill, and the position reduced by it.
/// `whole_position` says the position was to be closed completely; a rest that is
/// left then counts as "closing".
#[allow(clippy::too_many_arguments)]
pub(crate) async fn book_closing(
    book: &PerpsBook,
    task: &PerpsTask,
    position: &PerpsPosition,
    side: OrderSide,
    filled: f64,
    price: f64,
    cloid: String,
    oid: Option<u64>,
    at_ms: i64,
    whole_position: bool,
) -> Result<PerpsPosition, String> {
    book_closing_with_reason(
        book,
        task,
        position,
        side,
        filled,
        price,
        cloid,
        oid,
        at_ms,
        whole_position,
        SOURCE_CLOSE,
    )
    .await
}

/// [`book_closing`] with the reason the position is closed for. The reason is kept
/// while a close is pending, so that it survives every further attempt.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn book_closing_with_reason(
    book: &PerpsBook,
    task: &PerpsTask,
    position: &PerpsPosition,
    side: OrderSide,
    filled: f64,
    price: f64,
    cloid: String,
    oid: Option<u64>,
    at_ms: i64,
    whole_position: bool,
    reason: &str,
) -> Result<PerpsPosition, String> {
    if !position.size.is_finite() || position.size <= 0.0 {
        return Err("the position has no size to close".to_string());
    }
    let filled = filled.min(position.size);
    if !filled.is_finite() || filled <= 0.0 || !price.is_finite() || price <= 0.0 {
        return Err("the exchange reported a fill without a size or a price".to_string());
    }
    let previous = position.size;
    let remainder = round_size_down(previous - filled, SIZE_DECIMALS);
    let mut updated = position.clone();
    if remainder <= 0.0 {
        updated.size = 0.0;
        updated.margin_usdc = 0.0;
        updated.status = PositionStatus::Closed;
        updated.close_reason = Some(reason.to_string());
        updated.closed_at_ms = Some(at_ms);
    } else {
        updated.size = remainder;
        updated.margin_usdc = position.margin_usdc * remainder / previous;
        if whole_position {
            updated.status = PositionStatus::Closing;
            updated.close_reason = Some(reason.to_string());
        }
    }
    let stored = book
        .update_position(updated.clone())
        .await
        .map_err(|error| format!("the position could not be updated: {error}"))?;
    if !stored {
        return Err("the position could not be updated".to_string());
    }
    book.record_fill(OurFill {
        id: 0,
        task_id: task.id,
        position_id: position.id,
        coin: position.coin.clone(),
        side,
        size: filled,
        price,
        fee_usdc: filled * price * TAKER_FEE_RATE,
        realized_pnl_usdc: (price - position.entry_px) * filled * position.side.sign(),
        reduce_only: true,
        cloid,
        oid,
        mode: position.mode,
        at_ms,
    })
    .await
    .map_err(|error| format!("the closing fill could not be recorded: {error}"))?;
    Ok(updated)
}

/// What a close step did.
struct CloseOutcome {
    /// Size and average price of what was closed; `None` when nothing filled.
    closed: Option<(f64, f64)>,
    /// The requested size was closed.
    reached: bool,
    /// Why the last attempt did not fill completely.
    error: Option<String>,
}

/// Close `size` of the position in `coin`. `Ok(None)` means there was no position to
/// close. An order that does not fill completely is sent again for the rest, up to
/// `retries` times, each time priced from the current mid. `reason` is what the
/// position is closed for.
#[allow(clippy::too_many_arguments)]
async fn close_position(
    exchange: &dyn Exchange,
    book: &PerpsBook,
    state: &SharedState,
    task: &PerpsTask,
    coin: &str,
    asset: u32,
    side: OrderSide,
    size: f64,
    price: f64,
    reason: &str,
    retries: usize,
    retry_delay: Duration,
) -> Result<Option<CloseOutcome>, String> {
    let Some(mut position) = book
        .position_for_coin(coin, task.mode)
        .await
        .map_err(|error| format!("the book could not be read: {error}"))?
    else {
        return Ok(None);
    };
    if position.side.closing_order_side() != side {
        return Err(format!(
            "the close order does not reduce the {} position in {coin}",
            position.side.as_str()
        ));
    }
    let whole_position = size >= position.size;
    let target = position.size.min(size);
    let mut filled_total = 0.0;
    let mut notional = 0.0;
    let mut error = None;
    let mut reached = false;
    for attempt in 0..=retries {
        if attempt > 0 && !retry_delay.is_zero() {
            tokio::time::sleep(retry_delay).await;
        }
        let remaining = if filled_total == 0.0 {
            target
        } else {
            round_size_down(target - filled_total, SIZE_DECIMALS)
        };
        if remaining <= 0.0 {
            reached = true;
            break;
        }
        let order = OrderRequest {
            asset,
            coin: coin.to_string(),
            side,
            size: remaining,
            price: retry_price(state, task, coin, side, price, attempt),
            reduce_only: true,
            cloid: new_cloid(),
        };
        let (total_sz, avg_px, oid) = match exchange.place_order(&order).await {
            Ok(OrderOutcome::Filled {
                total_sz,
                avg_px,
                oid,
            }) if total_sz.is_finite()
                && total_sz > 0.0
                && avg_px.is_finite()
                && avg_px > 0.0 =>
            {
                (total_sz, avg_px, oid)
            }
            Ok(OrderOutcome::Filled { .. }) => {
                error = Some("the exchange reported a fill without a size or a price".to_string());
                continue;
            }
            Ok(OrderOutcome::Resting { .. }) => {
                error = Some("the closing order was not filled at once".to_string());
                continue;
            }
            Ok(OrderOutcome::Rejected(reason)) => {
                error = Some(redact(&reason));
                continue;
            }
            Err(reason) => {
                error = Some(redact(&reason));
                continue;
            }
        };
        let filled = total_sz.min(remaining);
        let updated = book_closing_with_reason(
            book,
            task,
            &position,
            side,
            filled,
            avg_px,
            order.cloid,
            Some(oid),
            now_ms(),
            whole_position,
            reason,
        )
        .await?;
        position = updated;
        filled_total += filled;
        notional += filled * avg_px;
        error = None;
        if position.status == PositionStatus::Closed
            || round_size_down(target - filled_total, SIZE_DECIMALS) <= 0.0
        {
            reached = true;
            break;
        }
    }
    if !reached && whole_position && position.status == PositionStatus::Open {
        position.status = PositionStatus::Closing;
        position.close_reason = Some(reason.to_string());
        let stored = book
            .update_position(position.clone())
            .await
            .map_err(|error| format!("the position could not be updated: {error}"))?;
        if !stored {
            return Err("the position could not be updated".to_string());
        }
    }
    let closed = if filled_total > 0.0 {
        Some((filled_total, notional / filled_total))
    } else {
        None
    };
    Ok(Some(CloseOutcome {
        closed,
        reached,
        error,
    }))
}

/// Close the whole of `position` on the exchange for a reason of its own: a source
/// that is gone, a close that is pending, or a hand. A position whose close is
/// already pending keeps the reason it was closed for.
///
/// `Ok(true)`: the position is closed. `Ok(false)`: nothing was closed, because the
/// market or its price is unknown or the position is no longer in the book. A close
/// that does not fill leaves the position as "closing"; it is tried again by the
/// next call.
#[allow(clippy::too_many_arguments)]
pub async fn close_whole(
    exchange: &dyn Exchange,
    book: &PerpsBook,
    state: &SharedState,
    task: &PerpsTask,
    position: &PerpsPosition,
    reason: &str,
    retries: usize,
    retry_delay: Duration,
) -> Result<bool, String> {
    if task.mode != TradingMode::Live || position.mode != TradingMode::Live {
        return Err(
            "a whole close on the exchange needs a task and a position that are set to live"
                .to_string(),
        );
    }
    let Some(market) = state.market(&position.coin) else {
        return Ok(false);
    };
    let Some(mid) = state
        .mid(&position.coin)
        .filter(|mid| mid.is_finite() && *mid > 0.0)
    else {
        return Ok(false);
    };
    // The position has to be in the book still, and it has to be the same one.
    let Some(current) = book
        .position_for_coin(&position.coin, TradingMode::Live)
        .await
        .map_err(|error| format!("the book could not be read: {error}"))?
        .filter(|current| current.id == position.id)
    else {
        return Ok(false);
    };
    let reason = current.close_reason.as_deref().unwrap_or(reason);
    let side = current.side.closing_order_side();
    let price = marketable_price(mid, side, task.close_slippage_pct, market.sz_decimals);
    let outcome = close_position(
        exchange,
        book,
        state,
        task,
        &current.coin,
        market.asset,
        side,
        current.size,
        price,
        reason,
        retries,
        retry_delay,
    )
    .await?;
    Ok(outcome.is_some_and(|outcome| outcome.reached))
}

/// The price of a close order: the step's own price for the first order, then the
/// current mid moved by the close slippage cap. Without a current price the step's
/// price stays.
fn retry_price(
    state: &SharedState,
    task: &PerpsTask,
    coin: &str,
    side: OrderSide,
    step_price: f64,
    attempt: usize,
) -> f64 {
    if attempt == 0 {
        return step_price;
    }
    match (state.mid(coin), state.market(coin)) {
        (Some(mid), Some(market)) if mid.is_finite() && mid > 0.0 => {
            marketable_price(mid, side, task.close_slippage_pct, market.sz_decimals)
        }
        _ => step_price,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, VecDeque};
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;
    use crate::perps::api::Network;
    use crate::perps::info::MarketInfo;
    use crate::perps::test_server;
    use crate::perps::types::{
        PerpsPosition, PositionSide, PositionStatus, SignalKind, SourceFill,
    };
    use crate::trader::paper::TradingMode;

    const NO_DELAY: Duration = Duration::ZERO;

    fn new_book() -> (tempfile::TempDir, PerpsBook) {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let book = PerpsBook::open(&directory.path().join("perps.db")).expect("the book opens");
        (directory, book)
    }

    fn task() -> PerpsTask {
        PerpsTask {
            id: 1,
            name: "top trader".to_string(),
            address: "0xsource".to_string(),
            coins: vec!["BTC".to_string()],
            enabled: true,
            mode: TradingMode::Live,
            margin_per_trade_usdc: 50.0,
            max_leverage: 20,
            min_source_notional_usdc: 100.0,
            slippage_pct: 0.003,
            close_slippage_pct: 0.01,
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_000_000,
        }
    }

    fn signal() -> SourceSignal {
        SourceSignal {
            address: "0xsource".to_string(),
            fill: SourceFill {
                address: "0xsource".to_string(),
                tid: 987,
                oid: 123,
                coin: "BTC".to_string(),
                side: OrderSide::Buy,
                px: 60000.0,
                sz: 0.5,
                start_position: 0.0,
                time_ms: 1_700_000_000_000,
                dir: "Open Long".to_string(),
                hash: "0xabc".to_string(),
                liquidation: false,
            },
            kind: SignalKind::Open,
            before: 0.0,
            after: 0.5,
        }
    }

    fn open_step() -> Step {
        Step::Open {
            coin: "BTC".to_string(),
            asset: 0,
            side: OrderSide::Buy,
            size: 0.00833,
            price: 60180.0,
            leverage: 10,
        }
    }

    fn close_step(size: f64) -> Step {
        Step::Close {
            coin: "BTC".to_string(),
            asset: 0,
            side: OrderSide::Sell,
            size,
            price: 59400.0,
        }
    }

    fn long_position() -> PerpsPosition {
        PerpsPosition {
            id: 0,
            task_id: 1,
            coin: "BTC".to_string(),
            side: PositionSide::Long,
            size: 0.00833,
            entry_px: 60000.0,
            leverage: 10,
            margin_usdc: 49.98,
            mode: TradingMode::Live,
            status: PositionStatus::Open,
            close_reason: None,
            opened_at_ms: 1_700_000_000_000,
            closed_at_ms: None,
            source_tid: 987,
        }
    }

    fn filled(total_sz: f64, avg_px: f64, oid: u64) -> Result<OrderOutcome, String> {
        Ok(OrderOutcome::Filled {
            total_sz,
            avg_px,
            oid,
        })
    }

    fn state_with_btc_mid(mid: f64) -> SharedState {
        let state = SharedState::new();
        state.set_markets(vec![MarketInfo {
            coin: "BTC".to_string(),
            asset: 0,
            sz_decimals: 5,
            max_leverage: 40,
        }]);
        state.set_mids(HashMap::from([("BTC".to_string(), mid)]), 1_700_000_000_000);
        state
    }

    #[track_caller]
    fn assert_near(actual: f64, expected: f64) {
        let tolerance = 1e-9 * expected.abs().max(1.0);
        assert!(
            (actual - expected).abs() <= tolerance,
            "{actual} is not {expected}"
        );
    }

    /// An exchange that answers from a script and records what it was asked.
    struct FakeExchange {
        leverage_answers: Mutex<VecDeque<Result<(), String>>>,
        order_answers: Mutex<VecDeque<Result<OrderOutcome, String>>>,
        leverage_calls: Mutex<Vec<(u32, u32)>>,
        orders: Mutex<Vec<OrderRequest>>,
    }

    impl FakeExchange {
        fn new(
            leverage: Vec<Result<(), String>>,
            orders: Vec<Result<OrderOutcome, String>>,
        ) -> Self {
            FakeExchange {
                leverage_answers: Mutex::new(leverage.into()),
                order_answers: Mutex::new(orders.into()),
                leverage_calls: Mutex::new(Vec::new()),
                orders: Mutex::new(Vec::new()),
            }
        }

        fn with_orders(orders: Vec<Result<OrderOutcome, String>>) -> Self {
            Self::new(Vec::new(), orders)
        }

        fn orders(&self) -> Vec<OrderRequest> {
            self.orders.lock().unwrap().clone()
        }

        fn leverage_calls(&self) -> Vec<(u32, u32)> {
            self.leverage_calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Exchange for FakeExchange {
        async fn set_leverage(&self, asset: u32, leverage: u32) -> Result<(), String> {
            self.leverage_calls.lock().unwrap().push((asset, leverage));
            self.leverage_answers
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err("no scripted leverage answer".to_string()))
        }

        async fn place_order(&self, order: &OrderRequest) -> Result<OrderOutcome, String> {
            self.orders.lock().unwrap().push(order.clone());
            self.order_answers
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err("no scripted order answer".to_string()))
        }
    }

    #[tokio::test]
    async fn an_opening_that_fills_completely_books_the_real_size_and_price() {
        let (_directory, book) = new_book();
        let exchange = FakeExchange::with_orders(vec![filled(0.00833, 60050.0, 77)]);
        let state = state_with_btc_mid(60000.0);

        let report = run_steps(
            &exchange,
            &book,
            &state,
            &task(),
            &signal(),
            &[open_step()],
            NO_DELAY,
        )
        .await;

        assert_eq!(report.steps_done, 1);
        assert_eq!(report.opened, Some((0.00833, 60050.0)));
        assert_eq!(report.closed, None);
        assert!(!report.pending_close);
        assert_eq!(report.error, None);

        let position = book
            .position_for_coin("BTC", TradingMode::Live)
            .await
            .unwrap()
            .expect("the position is booked");
        assert_eq!(position.task_id, 1);
        assert_eq!(position.side, PositionSide::Long);
        assert_eq!(position.size, 0.00833);
        assert_eq!(position.entry_px, 60050.0);
        assert_eq!(position.leverage, 10);
        assert_near(position.margin_usdc, 0.00833 * 60050.0 / 10.0);
        assert_eq!(position.status, PositionStatus::Open);
        assert_eq!(position.close_reason, None);
        assert_eq!(position.closed_at_ms, None);
        assert_eq!(position.source_tid, 987);

        let fills = book.fills(10).await.unwrap();
        assert_eq!(fills.len(), 1);
        let fill = &fills[0];
        assert_eq!(fill.position_id, position.id);
        assert_eq!(fill.coin, "BTC");
        assert_eq!(fill.side, OrderSide::Buy);
        assert_eq!(fill.size, 0.00833);
        assert_eq!(fill.price, 60050.0);
        assert_near(fill.fee_usdc, 0.00833 * 60050.0 * 0.00045);
        assert_eq!(fill.realized_pnl_usdc, 0.0);
        assert!(!fill.reduce_only);
        assert_eq!(fill.oid, Some(77));
        assert_eq!(fill.mode, TradingMode::Live);

        let orders = exchange.orders();
        assert_eq!(orders.len(), 1);
        assert_eq!(
            (orders[0].asset, orders[0].coin.as_str(), orders[0].side),
            (0, "BTC", OrderSide::Buy)
        );
        assert_eq!(
            (orders[0].size, orders[0].price, orders[0].reduce_only),
            (0.00833, 60180.0, false)
        );
        assert_eq!(orders[0].cloid, fill.cloid);
        assert_eq!(orders[0].cloid.len(), 34);
        assert!(orders[0].cloid.starts_with("0x"));
        assert!(exchange.leverage_calls().is_empty());
    }

    #[tokio::test]
    async fn an_order_that_rests_is_refused_or_fails_books_no_position() {
        let answers = vec![
            Ok(OrderOutcome::Resting { oid: 5 }),
            Ok(OrderOutcome::Rejected(
                "Insufficient margin to place order.".to_string(),
            )),
            Err("the exchange could not be reached".to_string()),
            filled(0.0, 60050.0, 78),
        ];
        for answer in answers {
            let (_directory, book) = new_book();
            let exchange = FakeExchange::with_orders(vec![answer.clone()]);

            let report = run_steps(
                &exchange,
                &book,
                &state_with_btc_mid(60000.0),
                &task(),
                &signal(),
                &[open_step()],
                NO_DELAY,
            )
            .await;

            assert_eq!(report.steps_done, 0, "{answer:?}");
            assert_eq!(report.opened, None, "{answer:?}");
            assert!(report.error.is_some(), "{answer:?}");
            assert_eq!(exchange.orders().len(), 1, "{answer:?}");
            assert!(book
                .position_for_coin("BTC", TradingMode::Live)
                .await
                .unwrap()
                .is_none());
            assert!(book.fills(10).await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn the_reason_of_the_exchange_reaches_the_report_without_addresses() {
        let (_directory, book) = new_book();
        let exchange = FakeExchange::with_orders(vec![Ok(OrderOutcome::Rejected(
            "Insufficient margin to place order.".to_string(),
        ))]);
        let report = run_steps(
            &exchange,
            &book,
            &state_with_btc_mid(60000.0),
            &task(),
            &signal(),
            &[open_step()],
            NO_DELAY,
        )
        .await;
        assert_eq!(
            report.error.as_deref(),
            Some("Insufficient margin to place order.")
        );

        let (_directory, book) = new_book();
        let exchange = FakeExchange::with_orders(vec![Ok(OrderOutcome::Rejected(
            "User or API Wallet 0x1111111111111111111111111111111111111111 does not exist."
                .to_string(),
        ))]);
        let report = run_steps(
            &exchange,
            &book,
            &state_with_btc_mid(60000.0),
            &task(),
            &signal(),
            &[open_step()],
            NO_DELAY,
        )
        .await;
        assert_eq!(
            report.error.as_deref(),
            Some("User or API Wallet 0x… does not exist.")
        );
    }

    #[tokio::test]
    async fn the_leverage_is_set_only_when_a_step_asks_for_it() {
        let (_directory, book) = new_book();
        let exchange = FakeExchange::new(vec![Ok(())], vec![filled(0.00833, 60050.0, 77)]);
        let steps = [
            Step::SetLeverage {
                coin: "BTC".to_string(),
                asset: 0,
                leverage: 10,
            },
            open_step(),
        ];

        let report = run_steps(
            &exchange,
            &book,
            &state_with_btc_mid(60000.0),
            &task(),
            &signal(),
            &steps,
            NO_DELAY,
        )
        .await;

        assert_eq!(exchange.leverage_calls(), vec![(0, 10)]);
        assert_eq!(exchange.orders().len(), 1);
        assert_eq!(report.steps_done, 2);
        assert_eq!(report.error, None);
        let position = book
            .position_for_coin("BTC", TradingMode::Live)
            .await
            .unwrap()
            .expect("the position is booked");
        assert_eq!(position.leverage, 10);

        let (_directory, book) = new_book();
        let exchange = FakeExchange::with_orders(vec![filled(0.00833, 60050.0, 77)]);
        let report = run_steps(
            &exchange,
            &book,
            &state_with_btc_mid(60000.0),
            &task(),
            &signal(),
            &[open_step()],
            NO_DELAY,
        )
        .await;
        assert!(exchange.leverage_calls().is_empty());
        assert_eq!(report.steps_done, 1);
    }

    #[tokio::test]
    async fn a_close_that_fills_half_is_ordered_again_for_the_rest() {
        let (_directory, book) = new_book();
        book.insert_position(long_position()).await.unwrap();
        let exchange = FakeExchange::with_orders(vec![
            filled(0.00416, 59500.0, 1),
            filled(0.00417, 59600.0, 2),
        ]);
        let state = state_with_btc_mid(59000.0);

        let report = run_steps(
            &exchange,
            &book,
            &state,
            &task(),
            &signal(),
            &[close_step(0.00833)],
            NO_DELAY,
        )
        .await;

        assert_eq!(report.steps_done, 1);
        assert_eq!(report.opened, None);
        assert!(!report.pending_close);
        assert_eq!(report.error, None);
        let (closed, average) = report.closed.expect("the closed size and price");
        assert_near(closed, 0.00833);
        assert_near(average, (0.00416 * 59500.0 + 0.00417 * 59600.0) / 0.00833);

        assert!(book
            .position_for_coin("BTC", TradingMode::Live)
            .await
            .unwrap()
            .is_none());
        let position = &book.positions(Some(TradingMode::Live), 10).await.unwrap()[0];
        assert_eq!(position.status, PositionStatus::Closed);
        assert_eq!(position.close_reason.as_deref(), Some("source"));
        assert!(position.closed_at_ms.is_some());
        assert_eq!(position.size, 0.0);

        let orders = exchange.orders();
        assert_eq!(orders.len(), 2);
        assert!(orders
            .iter()
            .all(|order| order.reduce_only && order.side == OrderSide::Sell && order.asset == 0));
        assert_near(orders[0].size, 0.00833);
        assert_eq!(orders[0].price, 59400.0);
        assert_near(orders[1].size, 0.00417);
        // The second order is priced from the current mid, 1 % below it.
        assert_eq!(orders[1].price, 58410.0);
        assert_ne!(orders[0].cloid, orders[1].cloid);

        let fills = book.fills(10).await.unwrap();
        assert_eq!(fills.len(), 2);
        assert_eq!((fills[0].oid, fills[1].oid), (Some(2), Some(1)));
        assert_eq!((fills[0].size, fills[1].size), (0.00417, 0.00416));
        assert_near(fills[1].realized_pnl_usdc, -2.08);
        assert_near(fills[0].realized_pnl_usdc, -1.668);
        assert_near(fills[1].fee_usdc, 0.00416 * 59500.0 * 0.00045);
        assert_near(fills[0].fee_usdc, 0.00417 * 59600.0 * 0.00045);
        assert!(fills.iter().all(|fill| fill.reduce_only));
    }

    #[tokio::test]
    async fn a_retry_keeps_the_price_of_the_step_when_no_current_price_is_known() {
        let (_directory, book) = new_book();
        book.insert_position(long_position()).await.unwrap();
        let exchange = FakeExchange::with_orders(vec![
            filled(0.00416, 59500.0, 1),
            filled(0.00417, 59600.0, 2),
        ]);

        let report = run_steps(
            &exchange,
            &book,
            &SharedState::new(),
            &task(),
            &signal(),
            &[close_step(0.00833)],
            NO_DELAY,
        )
        .await;

        assert_eq!(report.steps_done, 1);
        let orders = exchange.orders();
        assert_eq!(orders.len(), 2);
        assert_eq!(orders[1].price, 59400.0);
    }

    #[tokio::test]
    async fn a_close_that_never_fills_stays_pending_and_keeps_the_position() {
        let (_directory, book) = new_book();
        book.insert_position(long_position()).await.unwrap();
        let refusal = || {
            Ok(OrderOutcome::Rejected(
                "Order could not immediately match against any resting orders.".to_string(),
            ))
        };
        let exchange = FakeExchange::with_orders(vec![refusal(); 6]);

        let report = run_steps(
            &exchange,
            &book,
            &state_with_btc_mid(59000.0),
            &task(),
            &signal(),
            &[close_step(0.00833)],
            NO_DELAY,
        )
        .await;

        assert_eq!(report.steps_done, 0);
        assert_eq!(report.opened, None);
        assert_eq!(report.closed, None);
        assert!(report.pending_close);
        assert_eq!(
            report.error.as_deref(),
            Some("Order could not immediately match against any resting orders.")
        );
        // The first order and five retries.
        assert_eq!(exchange.orders().len(), 6);
        let position = book
            .position_for_coin("BTC", TradingMode::Live)
            .await
            .unwrap()
            .expect("the position is still there");
        assert_eq!(position.size, 0.00833);
        assert_eq!(position.status, PositionStatus::Closing);
        assert_eq!(
            position.close_reason.as_deref(),
            Some("source"),
            "a pending close keeps the reason it is closed for"
        );
        assert!(book.fills(10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_failed_leverage_setting_stops_before_any_order() {
        let (_directory, book) = new_book();
        let exchange = FakeExchange::new(
            vec![Err("Invalid leverage".to_string())],
            vec![filled(0.00833, 60050.0, 77)],
        );
        let steps = [
            Step::SetLeverage {
                coin: "BTC".to_string(),
                asset: 0,
                leverage: 10,
            },
            open_step(),
        ];

        let report = run_steps(
            &exchange,
            &book,
            &state_with_btc_mid(60000.0),
            &task(),
            &signal(),
            &steps,
            NO_DELAY,
        )
        .await;

        assert_eq!(report.steps_done, 0);
        assert_eq!(report.opened, None);
        assert_eq!(report.error.as_deref(), Some("Invalid leverage"));
        assert_eq!(exchange.leverage_calls(), vec![(0, 10)]);
        assert!(exchange.orders().is_empty());
        assert!(book
            .position_for_coin("BTC", TradingMode::Live)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn a_partial_close_reduces_the_position_and_keeps_it_open() {
        let (_directory, book) = new_book();
        book.insert_position(long_position()).await.unwrap();
        let exchange = FakeExchange::with_orders(vec![filled(0.00416, 59500.0, 1)]);

        let report = run_steps(
            &exchange,
            &book,
            &state_with_btc_mid(59000.0),
            &task(),
            &signal(),
            &[close_step(0.00416)],
            NO_DELAY,
        )
        .await;

        assert_eq!(report.steps_done, 1);
        assert_eq!(report.closed, Some((0.00416, 59500.0)));
        assert!(!report.pending_close);
        assert_eq!(report.error, None);
        assert_eq!(exchange.orders().len(), 1);

        let position = book
            .position_for_coin("BTC", TradingMode::Live)
            .await
            .unwrap()
            .expect("the rest of the position is still open");
        assert_near(position.size, 0.00417);
        assert_near(position.margin_usdc, 49.98 * 0.00417 / 0.00833);
        assert_eq!(position.status, PositionStatus::Open);
        assert_eq!(position.close_reason, None);
        assert_eq!(position.closed_at_ms, None);
        assert_eq!(position.entry_px, 60000.0);

        let fills = book.fills(10).await.unwrap();
        assert_eq!(fills.len(), 1);
        assert_near(fills[0].realized_pnl_usdc, -2.08);
        assert!(fills[0].reduce_only);
    }

    #[tokio::test]
    async fn a_partial_close_that_stays_incomplete_keeps_the_position_open() {
        let (_directory, book) = new_book();
        book.insert_position(long_position()).await.unwrap();
        let refusal = || {
            Ok(OrderOutcome::Rejected(
                "Order could not immediately match against any resting orders.".to_string(),
            ))
        };
        let exchange = FakeExchange::with_orders(vec![refusal(); 6]);

        let report = run_steps(
            &exchange,
            &book,
            &state_with_btc_mid(59000.0),
            &task(),
            &signal(),
            &[close_step(0.00416)],
            NO_DELAY,
        )
        .await;

        assert_eq!(report.steps_done, 0);
        assert!(report.pending_close);
        assert_eq!(
            report.error.as_deref(),
            Some("Order could not immediately match against any resting orders.")
        );
        assert_eq!(exchange.orders().len(), 6);
        let position = book
            .position_for_coin("BTC", TradingMode::Live)
            .await
            .unwrap()
            .expect("the position is still open");
        assert_eq!(position.size, 0.00833);
        assert_eq!(position.status, PositionStatus::Open);
        assert!(book.fills(10).await.unwrap().is_empty());
    }

    fn turn_steps() -> [Step; 3] {
        [
            close_step(0.00833),
            Step::SetLeverage {
                coin: "BTC".to_string(),
                asset: 0,
                leverage: 10,
            },
            Step::Open {
                coin: "BTC".to_string(),
                asset: 0,
                side: OrderSide::Sell,
                size: 0.00833,
                price: 59400.0,
                leverage: 10,
            },
        ]
    }

    #[tokio::test]
    async fn a_turn_closes_the_old_position_and_opens_the_new_one() {
        let (_directory, book) = new_book();
        book.insert_position(long_position()).await.unwrap();
        let exchange = FakeExchange::new(
            vec![Ok(())],
            vec![filled(0.00833, 59500.0, 1), filled(0.00833, 59400.0, 2)],
        );

        let report = run_steps(
            &exchange,
            &book,
            &state_with_btc_mid(59000.0),
            &task(),
            &signal(),
            &turn_steps(),
            NO_DELAY,
        )
        .await;

        assert_eq!(report.steps_done, 3);
        assert_eq!(report.opened, Some((0.00833, 59400.0)));
        assert_eq!(report.closed, Some((0.00833, 59500.0)));
        assert!(!report.pending_close);
        assert_eq!(report.error, None);
        assert_eq!(exchange.leverage_calls(), vec![(0, 10)]);
        let orders = exchange.orders();
        assert_eq!(orders.len(), 2);
        assert!(orders[0].reduce_only);
        assert!(!orders[1].reduce_only);
        assert_eq!(orders[1].side, OrderSide::Sell);

        let open = book
            .position_for_coin("BTC", TradingMode::Live)
            .await
            .unwrap()
            .expect("the new position is booked");
        assert_eq!(open.side, PositionSide::Short);
        assert_eq!(open.size, 0.00833);
        assert_eq!(open.entry_px, 59400.0);
        assert_eq!(open.status, PositionStatus::Open);

        let all = book.positions(Some(TradingMode::Live), 10).await.unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[1].status, PositionStatus::Closed);
        assert_eq!(all[1].close_reason.as_deref(), Some("source"));
    }

    #[tokio::test]
    async fn a_turn_whose_close_stays_pending_does_not_open_the_new_side() {
        let (_directory, book) = new_book();
        book.insert_position(long_position()).await.unwrap();
        let refusal = || {
            Ok(OrderOutcome::Rejected(
                "Order could not immediately match against any resting orders.".to_string(),
            ))
        };
        let exchange = FakeExchange::with_orders(vec![refusal(); 6]);

        let report = run_steps(
            &exchange,
            &book,
            &state_with_btc_mid(59000.0),
            &task(),
            &signal(),
            &turn_steps(),
            NO_DELAY,
        )
        .await;

        assert_eq!(report.steps_done, 0);
        assert_eq!(report.opened, None);
        assert!(report.pending_close);
        assert!(exchange.leverage_calls().is_empty());
        let orders = exchange.orders();
        assert_eq!(orders.len(), 6);
        assert!(orders.iter().all(|order| order.reduce_only));
        let position = book
            .position_for_coin("BTC", TradingMode::Live)
            .await
            .unwrap()
            .expect("the old position is still there");
        assert_eq!(position.side, PositionSide::Long);
        assert_eq!(position.size, 0.00833);
        assert_eq!(position.status, PositionStatus::Closing);
    }

    #[tokio::test]
    async fn a_close_without_a_position_or_against_it_sends_nothing() {
        let (_directory, book) = new_book();
        let exchange = FakeExchange::with_orders(vec![filled(0.00833, 59500.0, 1)]);
        let report = run_steps(
            &exchange,
            &book,
            &state_with_btc_mid(59000.0),
            &task(),
            &signal(),
            &[close_step(0.00833)],
            NO_DELAY,
        )
        .await;
        assert_eq!(report.steps_done, 0);
        assert_eq!(report.closed, None);
        assert!(!report.pending_close);
        assert_eq!(report.error, None);
        assert!(exchange.orders().is_empty());

        book.insert_position(long_position()).await.unwrap();
        let against = Step::Close {
            coin: "BTC".to_string(),
            asset: 0,
            side: OrderSide::Buy,
            size: 0.00833,
            price: 60600.0,
        };
        let report = run_steps(
            &exchange,
            &book,
            &state_with_btc_mid(59000.0),
            &task(),
            &signal(),
            &[against],
            NO_DELAY,
        )
        .await;
        assert_eq!(report.steps_done, 0);
        assert!(report.error.is_some());
        assert!(exchange.orders().is_empty());
        let position = book
            .position_for_coin("BTC", TradingMode::Live)
            .await
            .unwrap()
            .expect("the position is untouched");
        assert_eq!(position.size, 0.00833);
        assert_eq!(position.status, PositionStatus::Open);
    }

    #[tokio::test]
    async fn a_close_never_orders_more_than_the_position_holds() {
        let (_directory, book) = new_book();
        book.insert_position(long_position()).await.unwrap();
        let exchange = FakeExchange::with_orders(vec![filled(0.00833, 59500.0, 1)]);

        let report = run_steps(
            &exchange,
            &book,
            &state_with_btc_mid(59000.0),
            &task(),
            &signal(),
            &[close_step(0.01)],
            NO_DELAY,
        )
        .await;

        assert_eq!(report.steps_done, 1);
        assert!(!report.pending_close);
        assert_eq!(report.error, None);
        let orders = exchange.orders();
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].size, 0.00833);
        let position = &book.positions(Some(TradingMode::Live), 10).await.unwrap()[0];
        assert_eq!(position.status, PositionStatus::Closed);
        assert_eq!(position.close_reason.as_deref(), Some("source"));
    }

    #[tokio::test]
    async fn an_opening_for_a_market_that_is_already_open_is_not_booked_twice() {
        let (_directory, book) = new_book();
        book.insert_position(long_position()).await.unwrap();
        let exchange = FakeExchange::with_orders(vec![filled(0.00833, 60050.0, 77)]);

        let report = run_steps(
            &exchange,
            &book,
            &state_with_btc_mid(60000.0),
            &task(),
            &signal(),
            &[open_step()],
            NO_DELAY,
        )
        .await;

        assert_eq!(report.steps_done, 0);
        assert_eq!(report.opened, None);
        assert!(report.error.is_some());
        let open = book.open_positions(Some(TradingMode::Live)).await.unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].entry_px, 60000.0);
        assert!(book.fills(10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_live_run_refuses_a_task_that_is_not_set_to_live() {
        let (_directory, book) = new_book();
        let exchange = FakeExchange::with_orders(vec![filled(0.00833, 60050.0, 77)]);
        let mut task = task();
        task.mode = TradingMode::Paper;

        let report = run_steps(
            &exchange,
            &book,
            &state_with_btc_mid(60000.0),
            &task,
            &signal(),
            &[open_step()],
            NO_DELAY,
        )
        .await;

        assert_eq!(report.steps_done, 0);
        assert!(report.error.is_some());
        assert!(exchange.orders().is_empty());
        assert!(book.open_positions(None).await.unwrap().is_empty());
    }

    fn signer() -> AgentSigner {
        let file: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/perps/hl_signing_vectors.json"
        ))
        .expect("the recorded vectors parse");
        AgentSigner::from_hex(file["private_key"].as_str().unwrap())
            .expect("the recorded key parses")
    }

    async fn live_executor(exchange_url: &str, vault: Option<[u8; 20]>) -> LiveExecutor {
        let api = HyperliquidApi::with_client(
            Network::Testnet,
            "http://127.0.0.1:1",
            exchange_url,
            test_server::client(),
        );
        LiveExecutor::new(api, signer(), vault)
    }

    #[tokio::test]
    async fn the_live_executor_sends_a_signed_leverage_update() {
        let (url, request) = test_server::serve(
            "200 OK",
            r#"{"status":"ok","response":{"type":"updateLeverage"}}"#,
        )
        .await;
        let executor = live_executor(&url, None).await;

        executor
            .set_leverage(5, 10)
            .await
            .expect("the leverage is set");

        let body = test_server::request_body(&request.await.unwrap());
        assert_eq!(
            body["action"],
            json!({"type": "updateLeverage", "asset": 5, "isCross": false, "leverage": 10})
        );
        assert_eq!(body["vaultAddress"], json!(null));
        assert_eq!(body["expiresAfter"], json!(null));
        let nonce = body["nonce"].as_u64().expect("a nonce");
        assert!((nonce as i64 - crate::perps::now_ms()).abs() < 5_000);
        let signature = &body["signature"];
        assert!(signature["v"] == json!(27) || signature["v"] == json!(28));
        for part in ["r", "s"] {
            let value = signature[part].as_str().expect("a signature part");
            assert!(value.starts_with("0x") && value.len() == 66);
            assert!(value[2..].bytes().all(|byte| byte.is_ascii_hexdigit()));
        }
    }

    #[tokio::test]
    async fn the_live_executor_sends_a_signed_immediate_order() {
        let answer = r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"filled":{"totalSz":"0.00833","avgPx":"60050.0","oid":77}}]}}}"#;
        let (url, request) = test_server::serve("200 OK", answer).await;
        let executor = live_executor(&url, None).await;
        let order = OrderRequest {
            asset: 0,
            coin: "BTC".to_string(),
            side: OrderSide::Buy,
            size: 0.00833,
            price: 60180.0,
            reduce_only: false,
            cloid: format!("0x{}", "ab".repeat(16)),
        };

        let outcome = executor.place_order(&order).await.expect("the order is sent");

        assert_eq!(
            outcome,
            OrderOutcome::Filled {
                total_sz: 0.00833,
                avg_px: 60050.0,
                oid: 77
            }
        );
        let body = test_server::request_body(&request.await.unwrap());
        assert_eq!(body["action"]["type"], json!("order"));
        assert_eq!(body["action"]["grouping"], json!("na"));
        let wire = &body["action"]["orders"][0];
        assert_eq!(wire["a"], json!(0));
        assert_eq!(wire["b"], json!(true));
        assert_eq!(wire["p"], json!("60180"));
        assert_eq!(wire["s"], json!("0.00833"));
        assert_eq!(wire["r"], json!(false));
        assert_eq!(wire["t"], json!({"limit": {"tif": "Ioc"}}));
        assert_eq!(wire["c"], json!(order.cloid));

        let (url, request) = test_server::serve("200 OK", answer).await;
        let executor = live_executor(&url, None).await;
        let order = OrderRequest {
            side: OrderSide::Sell,
            reduce_only: true,
            ..order
        };
        executor.place_order(&order).await.expect("the order is sent");
        let body = test_server::request_body(&request.await.unwrap());
        let wire = &body["action"]["orders"][0];
        assert_eq!(wire["b"], json!(false));
        assert_eq!(wire["r"], json!(true));
    }

    #[tokio::test]
    async fn the_nonce_of_the_live_executor_never_repeats() {
        let executor = live_executor("http://127.0.0.1:1", None).await;
        let before = crate::perps::now_ms() as u64;
        let nonces: Vec<u64> = (0..2_000).map(|_| executor.next_nonce()).collect();
        let after = crate::perps::now_ms() as u64;

        assert!(nonces[0] >= before && nonces[0] <= after + 1);
        assert!(nonces.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(nonces[1_999] - nonces[0] < 5_000);
    }

    #[tokio::test]
    async fn a_vault_is_named_in_the_request_and_the_exchange_text_is_reported_without_addresses()
    {
        let (url, request) = test_server::serve(
            "200 OK",
            r#"{"status":"err","response":"User or API Wallet 0x1111111111111111111111111111111111111111 does not exist."}"#,
        )
        .await;
        let executor = live_executor(&url, Some([0x22; 20])).await;

        let error = executor
            .set_leverage(5, 10)
            .await
            .expect_err("the exchange refuses");

        assert_eq!(error, "User or API Wallet 0x… does not exist.");
        let body = test_server::request_body(&request.await.unwrap());
        assert_eq!(body["vaultAddress"], json!(format!("0x{}", "22".repeat(20))));
    }

    #[tokio::test]
    async fn the_live_executor_sends_nothing_without_a_positive_size_and_price() {
        // Nothing listens on this address: a request that is sent anyway fails with
        // the transport's own text.
        let executor = live_executor("http://127.0.0.1:1", None).await;
        let order = OrderRequest {
            asset: 0,
            coin: "BTC".to_string(),
            side: OrderSide::Buy,
            size: 0.00833,
            price: 60180.0,
            reduce_only: false,
            cloid: format!("0x{}", "ab".repeat(16)),
        };
        let invalid = [
            (0.0, 60180.0),
            (-0.00833, 60180.0),
            (f64::NAN, 60180.0),
            (0.00833, 0.0),
            (0.00833, f64::INFINITY),
        ];
        for (size, price) in invalid {
            let order = OrderRequest {
                size,
                price,
                ..order.clone()
            };
            let error = executor
                .place_order(&order)
                .await
                .expect_err("nothing is sent");
            assert_eq!(error, "an order needs a positive size and price");
        }
    }

    #[tokio::test]
    async fn a_whole_position_can_be_closed_with_a_reason_of_its_own() {
        let (_directory, book) = new_book();
        let stored = book.insert_position(long_position()).await.unwrap();
        let exchange = FakeExchange::with_orders(vec![filled(0.00833, 59000.0, 5)]);
        let state = state_with_btc_mid(59000.0);

        let closed = close_whole(
            &exchange, &book, &state, &task(), &stored, "source_flat", 0, NO_DELAY,
        )
        .await
        .expect("the close is sent");

        assert!(closed);
        let orders = exchange.orders();
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].asset, 0);
        assert_eq!(orders[0].side, OrderSide::Sell);
        assert_eq!(orders[0].size, 0.00833);
        assert_eq!(orders[0].price, 58410.0);
        assert!(orders[0].reduce_only);

        let all = book
            .positions(Some(TradingMode::Live), 10)
            .await
            .unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, stored.id);
        assert_eq!(all[0].status, PositionStatus::Closed);
        assert_eq!(all[0].close_reason.as_deref(), Some("source_flat"));
        assert_eq!(all[0].size, 0.0);
        let fills = book.fills(10).await.unwrap();
        assert_eq!(fills.len(), 1);
        assert_near(fills[0].realized_pnl_usdc, -8.33);
        assert!(fills[0].reduce_only);
    }

    #[tokio::test]
    async fn a_whole_close_that_stays_pending_is_tried_again_and_keeps_its_reason() {
        let (_directory, book) = new_book();
        let stored = book.insert_position(long_position()).await.unwrap();
        let refusal = || {
            Ok(OrderOutcome::Rejected(
                "Order could not immediately match against any resting orders.".to_string(),
            ))
        };
        let exchange = FakeExchange::with_orders(vec![refusal(); 3]);
        let state = state_with_btc_mid(59000.0);

        let closed = close_whole(
            &exchange, &book, &state, &task(), &stored, "manual", 2, NO_DELAY,
        )
        .await
        .expect("the close is sent");

        assert!(!closed);
        assert_eq!(exchange.orders().len(), 3, "the first order and two retries");
        let pending = book
            .position_for_coin("BTC", TradingMode::Live)
            .await
            .unwrap()
            .expect("the position is still there");
        assert_eq!(pending.status, PositionStatus::Closing);
        assert_eq!(pending.close_reason.as_deref(), Some("manual"));

        let exchange = FakeExchange::with_orders(vec![filled(0.00833, 59000.0, 9)]);
        let closed = close_whole(
            &exchange, &book, &state, &task(), &pending, "source", 0, NO_DELAY,
        )
        .await
        .expect("the close is sent again");

        assert!(closed);
        let all = book
            .positions(Some(TradingMode::Live), 10)
            .await
            .unwrap();
        assert_eq!(all[0].status, PositionStatus::Closed);
        assert_eq!(
            all[0].close_reason.as_deref(),
            Some("manual"),
            "the reason of the first attempt is kept"
        );
    }

    #[tokio::test]
    async fn a_whole_close_needs_a_market_a_price_and_a_position() {
        let (_directory, book) = new_book();
        let stored = book.insert_position(long_position()).await.unwrap();
        let exchange = FakeExchange::with_orders(vec![filled(0.00833, 59000.0, 5)]);

        // Neither a market nor a price is known.
        assert!(!close_whole(
            &exchange,
            &book,
            &SharedState::new(),
            &task(),
            &stored,
            "manual",
            0,
            NO_DELAY,
        )
        .await
        .expect("nothing is sent"));

        // A market, but no price.
        let without_price = SharedState::new();
        without_price.set_markets(vec![MarketInfo {
            coin: "BTC".to_string(),
            asset: 0,
            sz_decimals: 5,
            max_leverage: 40,
        }]);
        assert!(!close_whole(
            &exchange,
            &book,
            &without_price,
            &task(),
            &stored,
            "manual",
            0,
            NO_DELAY,
        )
        .await
        .expect("nothing is sent"));
        assert!(exchange.orders().is_empty());

        // The position is not in the book any more.
        let mut unknown = stored.clone();
        unknown.id = stored.id + 1000;
        assert!(!close_whole(
            &exchange,
            &book,
            &state_with_btc_mid(59000.0),
            &task(),
            &unknown,
            "manual",
            0,
            NO_DELAY,
        )
        .await
        .expect("nothing is sent"));
        assert!(exchange.orders().is_empty());
        assert_eq!(
            book.position_for_coin("BTC", TradingMode::Live)
                .await
                .unwrap(),
            Some(stored)
        );
    }

    #[tokio::test]
    async fn a_whole_close_refuses_a_position_that_is_not_live() {
        let (_directory, book) = new_book();
        let mut paper_task = task();
        paper_task.mode = TradingMode::Paper;
        let mut paper_position = long_position();
        paper_position.mode = TradingMode::Paper;
        let stored = book.insert_position(paper_position).await.unwrap();
        let exchange = FakeExchange::with_orders(vec![filled(0.00833, 59000.0, 5)]);

        let error = close_whole(
            &exchange,
            &book,
            &state_with_btc_mid(59000.0),
            &paper_task,
            &stored,
            "manual",
            0,
            NO_DELAY,
        )
        .await
        .expect_err("a paper position is not closed on the exchange");

        assert!(error.contains("live"), "{error}");
        assert!(exchange.orders().is_empty());
    }
}
