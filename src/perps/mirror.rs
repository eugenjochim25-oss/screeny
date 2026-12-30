// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! What Screeny does when a watched wallet trades: the steps for the user's own
//! account, or the reason why nothing happens. Pure logic, no network.
//!
//! The rules, in short:
//!
//! - Opening: the same direction, the leverage of the source capped at 20x and at the
//!   market's maximum, isolated, with a fixed margin per position.
//! - Decreasing: the same share of the position, reduce-only. A remainder worth less
//!   than the minimum order value is not left behind.
//! - Closing: the whole position, reduce-only, however old the signal is.
//! - Flipping: close the old position, then open the new one. The close is never
//!   dropped; the open is subject to every rule of an opening.
//! - Increasing: not copied.
//! - Several tasks may watch the same market. The book holds one position per market
//!   and mode, and it belongs to the task that opened it: the signal of another task
//!   never reduces, closes or flips it.

use serde::Serialize;

use super::info::MarketInfo;
use super::types::{
    OrderSide, PerpsPosition, PerpsTask, PositionSide, SignalKind, SourceSignal,
};
use super::wire::{marketable_price, round_size_down};

/// The limits that hold for every task.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limits {
    /// The highest leverage any task may use.
    pub max_leverage: u32,
    /// The margin all open perps positions together may use, in USDC.
    pub total_margin_usdc: f64,
    /// An opening signal older than this is not followed.
    pub max_signal_age_ms: i64,
    /// The exchange refuses orders below this value.
    pub min_order_notional_usdc: f64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_leverage: 20,
            total_margin_usdc: 300.0,
            max_signal_age_ms: 2_000,
            min_order_notional_usdc: 10.0,
        }
    }
}

/// Everything one decision needs.
#[derive(Debug, Clone)]
pub struct MirrorInput<'a> {
    pub task: &'a PerpsTask,
    pub signal: &'a SourceSignal,
    /// The leverage the source uses for this market, from its last account state.
    pub source_leverage: Option<u32>,
    pub market: Option<&'a MarketInfo>,
    /// The current mid price of the market.
    pub mid: Option<f64>,
    /// The position Screeny holds in this market according to its book. It may
    /// belong to another task that watches the same market.
    pub our_position: Option<&'a PerpsPosition>,
    /// The leverage setting of the account for this market: cross and value.
    pub our_leverage: Option<(bool, u32)>,
    /// The margin the account can still use, in USDC.
    pub free_margin: Option<f64>,
    /// The margin all open perps positions in the book use together, in USDC.
    pub total_margin_used: f64,
    /// The account holds a position in this market that Screeny did not open.
    pub foreign_position: bool,
    /// A reason from outside the mirror rules that forbids opening. It never
    /// stops a close.
    pub open_blocked: Option<SkipReason>,
    pub limits: &'a Limits,
    pub now_ms: i64,
}

/// One action for the user's own account.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// Set the account's leverage for the market.
    SetLeverage {
        coin: String,
        asset: u32,
        leverage: u32,
    },
    /// Open a position with an immediate order.
    Open {
        coin: String,
        asset: u32,
        side: OrderSide,
        size: f64,
        price: f64,
        leverage: u32,
    },
    /// Reduce a position with an immediate reduce-only order.
    Close {
        coin: String,
        asset: u32,
        side: OrderSide,
        size: f64,
        price: f64,
    },
}

/// Why nothing is done for a signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    /// The task does not copy this market.
    NotWatched,
    /// The account holds a position in this market that Screeny did not open.
    ForeignPosition,
    /// The exchange is unknown.
    NoMarket,
    /// There is no current price.
    NoMid,
    /// The opening signal is older than allowed.
    SignalStale,
    /// The leverage of the source is not known.
    NoSourceState,
    /// Screeny already holds a position in this market.
    AlreadyOpen,
    /// The position of the source is worth less than the task copies.
    SourceTooSmall,
    /// The order would be worth less than the exchange accepts.
    BelowMinNotional,
    /// The position would exceed the total margin.
    MarginCap,
    /// The account has less free margin than the position needs.
    InsufficientCollateral,
    /// The source made its position larger; that is not copied.
    IncreasesNotCopied,
    /// Screeny holds no position in this market.
    NoPosition,
    /// The position in this market belongs to another task that watches it too.
    HeldByOtherTask,
    /// Screeny holds the opposite direction; the reconciler deals with it.
    SideMismatch,
    /// The partial close would send or leave less than the exchange accepts.
    BelowMinClose,
    /// The fill stream is not connected or has been silent for too long.
    StreamStale,
    /// The state of the source or of the account is missing or too old.
    StateStale,
    /// The exchange failed several times in a row; openings are paused.
    ExchangePaused,
}

impl SkipReason {
    /// The id used in the log and in the API.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotWatched => "not_watched",
            Self::ForeignPosition => "foreign_position",
            Self::NoMarket => "no_market",
            Self::NoMid => "no_mid",
            Self::SignalStale => "signal_stale",
            Self::NoSourceState => "no_source_state",
            Self::AlreadyOpen => "already_open",
            Self::SourceTooSmall => "source_too_small",
            Self::BelowMinNotional => "below_min_notional",
            Self::MarginCap => "margin_cap",
            Self::InsufficientCollateral => "insufficient_collateral",
            Self::IncreasesNotCopied => "increases_not_copied",
            Self::NoPosition => "no_position",
            Self::HeldByOtherTask => "held_by_other_task",
            Self::SideMismatch => "side_mismatch",
            Self::BelowMinClose => "below_min_close",
            Self::StreamStale => "stream_stale",
            Self::StateStale => "state_stale",
            Self::ExchangePaused => "exchange_paused",
        }
    }
}

/// What is to be done for a signal.
#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    /// The steps, in the order they are to be executed.
    pub steps: Vec<Step>,
    /// Why the opening part of a flip was left out. The close is always kept.
    pub open_skipped: Option<SkipReason>,
}

/// The margin sums are decimal amounts; this absorbs their representation error so
/// that a position which lands exactly on the cap is not refused.
const MARGIN_TOLERANCE: f64 = 1e-6;

/// Decide what a signal of a watched wallet means for the user's own account.
pub fn decide(input: &MirrorInput<'_>) -> Result<Decision, SkipReason> {
    let signal = input.signal;
    if !input.task.watches(&signal.fill.coin) {
        return Err(SkipReason::NotWatched);
    }
    if input.foreign_position {
        return Err(SkipReason::ForeignPosition);
    }
    let market = input.market.ok_or(SkipReason::NoMarket)?;
    let mid = input
        .mid
        .filter(|price| price.is_finite() && *price > 0.0)
        .ok_or(SkipReason::NoMid)?;

    match signal.kind {
        SignalKind::Increase => Err(SkipReason::IncreasesNotCopied),
        SignalKind::Open => {
            if input.our_position.is_some() {
                return Err(SkipReason::AlreadyOpen);
            }
            opening(input, market, mid).map(|steps| Decision {
                steps,
                open_skipped: None,
            })
        }
        SignalKind::Decrease | SignalKind::Close => {
            let position = input.our_position.ok_or(SkipReason::NoPosition)?;
            if position.task_id != input.task.id {
                return Err(SkipReason::HeldByOtherTask);
            }
            closing(input, market, mid, position).map(|step| Decision {
                steps: vec![step],
                open_skipped: None,
            })
        }
        SignalKind::Flip => match input.our_position {
            None => opening(input, market, mid).map(|steps| Decision {
                steps,
                open_skipped: None,
            }),
            Some(position) => {
                // The position of another task is left as it is, in either direction.
                if position.task_id != input.task.id {
                    return Err(SkipReason::AlreadyOpen);
                }
                let new_side =
                    PositionSide::from_signed(signal.after).ok_or(SkipReason::SideMismatch)?;
                if position.side == new_side {
                    return Err(SkipReason::AlreadyOpen);
                }
                // The close comes first and is never dropped; only the opening part of
                // the flip is subject to the rules of an opening.
                let size = full_size(position, mid, input.limits)?;
                let close = close_step(position, size, market, mid, input.task);
                match opening(input, market, mid) {
                    Ok(mut steps) => {
                        steps.insert(0, close);
                        Ok(Decision {
                            steps,
                            open_skipped: None,
                        })
                    }
                    Err(reason) => Ok(Decision {
                        steps: vec![close],
                        open_skipped: Some(reason),
                    }),
                }
            }
        },
    }
}

/// The steps that open a position in the direction the source holds after its fill.
fn opening(
    input: &MirrorInput<'_>,
    market: &MarketInfo,
    mid: f64,
) -> Result<Vec<Step>, SkipReason> {
    let signal = input.signal;
    let task = input.task;
    let limits = input.limits;

    // The guards come before every other rule: while the data or the path to the
    // exchange is not sound, nothing is opened.
    if let Some(reason) = input.open_blocked {
        return Err(reason);
    }
    if input.now_ms - signal.fill.time_ms > limits.max_signal_age_ms {
        return Err(SkipReason::SignalStale);
    }
    let source_leverage = input.source_leverage.ok_or(SkipReason::NoSourceState)?;
    let side = PositionSide::from_signed(signal.after).ok_or(SkipReason::SourceTooSmall)?;
    if signal.after.abs() * signal.fill.px < task.min_source_notional_usdc {
        return Err(SkipReason::SourceTooSmall);
    }

    let leverage = source_leverage
        .min(limits.max_leverage)
        .min(task.max_leverage)
        .min(market.max_leverage)
        .max(1);
    let size = round_size_down(
        task.margin_per_trade_usdc * f64::from(leverage) / mid,
        market.sz_decimals,
    );
    if size * mid < limits.min_order_notional_usdc {
        return Err(SkipReason::BelowMinNotional);
    }
    if input.total_margin_used + task.margin_per_trade_usdc
        > limits.total_margin_usdc + MARGIN_TOLERANCE
    {
        return Err(SkipReason::MarginCap);
    }
    match input.free_margin {
        Some(free) if free >= task.margin_per_trade_usdc => {}
        _ => return Err(SkipReason::InsufficientCollateral),
    }

    let order_side = side.opening_order_side();
    let mut steps = Vec::with_capacity(2);
    if input.our_leverage != Some((false, leverage)) {
        steps.push(Step::SetLeverage {
            coin: signal.fill.coin.clone(),
            asset: market.asset,
            leverage,
        });
    }
    steps.push(Step::Open {
        coin: signal.fill.coin.clone(),
        asset: market.asset,
        side: order_side,
        size,
        price: marketable_price(mid, order_side, task.slippage_pct, market.sz_decimals),
        leverage,
    });
    Ok(steps)
}

/// The step that reduces our position by the share the source gave up.
fn closing(
    input: &MirrorInput<'_>,
    market: &MarketInfo,
    mid: f64,
    position: &PerpsPosition,
) -> Result<Step, SkipReason> {
    let signal = input.signal;
    let source_side = PositionSide::from_signed(signal.before).ok_or(SkipReason::SideMismatch)?;
    if position.side != source_side {
        return Err(SkipReason::SideMismatch);
    }

    let minimum = input.limits.min_order_notional_usdc;
    // A remainder of the source below its minimum size is treated as closed.
    let source_left = signal.after.abs() * signal.fill.px;
    let size = if signal.kind == SignalKind::Close
        || source_left < input.task.min_source_notional_usdc
    {
        full_size(position, mid, input.limits)?
    } else {
        let before = signal.before.abs();
        let fraction = (before - signal.after.abs()) / before;
        let size = round_size_down(position.size * fraction, market.sz_decimals);
        // Neither the order nor what it leaves behind may be below the minimum value.
        if size * mid < minimum || (position.size - size) * mid < minimum {
            return Err(SkipReason::BelowMinClose);
        }
        size
    };
    Ok(close_step(position, size, market, mid, input.task))
}

/// The whole size of a position, if the exchange accepts an order of that value.
fn full_size(position: &PerpsPosition, mid: f64, limits: &Limits) -> Result<f64, SkipReason> {
    if position.size * mid < limits.min_order_notional_usdc {
        return Err(SkipReason::BelowMinClose);
    }
    Ok(position.size)
}

fn close_step(
    position: &PerpsPosition,
    size: f64,
    market: &MarketInfo,
    mid: f64,
    task: &PerpsTask,
) -> Step {
    let side = position.side.closing_order_side();
    Step::Close {
        coin: position.coin.clone(),
        asset: market.asset,
        side,
        size,
        price: marketable_price(mid, side, task.close_slippage_pct, market.sz_decimals),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::perps::signal::classify;
    use crate::perps::types::{PositionStatus, SourceFill};
    use crate::trader::paper::TradingMode;

    const NOW: i64 = 1_700_000_000_000;

    struct World {
        task: PerpsTask,
        limits: Limits,
        btc: MarketInfo,
        eth: MarketInfo,
        sol: MarketInfo,
        long: PerpsPosition,
        short: PerpsPosition,
    }

    fn market(coin: &str, asset: u32, sz_decimals: u8, max_leverage: u32) -> MarketInfo {
        MarketInfo {
            coin: coin.to_string(),
            asset,
            sz_decimals,
            max_leverage,
        }
    }

    fn position(side: PositionSide, size: f64) -> PerpsPosition {
        PerpsPosition {
            id: 7,
            task_id: 1,
            coin: "BTC".to_string(),
            side,
            size,
            entry_px: 60_000.0,
            leverage: 10,
            margin_usdc: 50.0,
            mode: TradingMode::Paper,
            status: PositionStatus::Open,
            close_reason: None,
            opened_at_ms: NOW,
            closed_at_ms: None,
            source_tid: 42,
        }
    }

    fn world() -> World {
        World {
            task: PerpsTask {
                id: 1,
                name: "top trader".to_string(),
                address: "0xsource".to_string(),
                coins: vec!["BTC".to_string(), "ETH".to_string(), "SOL".to_string()],
                enabled: true,
                mode: TradingMode::Paper,
                margin_per_trade_usdc: 50.0,
                max_leverage: 20,
                min_source_notional_usdc: 100.0,
                slippage_pct: 0.003,
                close_slippage_pct: 0.01,
                created_at_ms: NOW,
                updated_at_ms: NOW,
            },
            limits: Limits::default(),
            btc: market("BTC", 0, 5, 40),
            eth: market("ETH", 1, 4, 25),
            sol: market("SOL", 5, 2, 20),
            long: position(PositionSide::Long, 0.00833),
            short: position(PositionSide::Short, 0.00833),
        }
    }

    fn fill(
        coin: &str,
        side: OrderSide,
        sz: f64,
        start: f64,
        px: f64,
        age_ms: i64,
    ) -> SourceFill {
        SourceFill {
            address: "0xsource".to_string(),
            tid: 1,
            oid: 2,
            coin: coin.to_string(),
            side,
            px,
            sz,
            start_position: start,
            time_ms: NOW - age_ms,
            dir: String::new(),
            hash: String::new(),
            liquidation: false,
        }
    }

    /// The source opens a long from flat.
    fn long_open(coin: &str, sz: f64, px: f64) -> SourceSignal {
        classify(&fill(coin, OrderSide::Buy, sz, 0.0, px, 0))
    }

    /// The source opens a short from flat.
    fn short_open(coin: &str, sz: f64, px: f64) -> SourceSignal {
        classify(&fill(coin, OrderSide::Sell, sz, 0.0, px, 0))
    }

    /// The source sells `sz` of a long of 1.0: less than 1.0 decreases, 1.0 closes.
    fn long_reduces(coin: &str, sz: f64, px: f64) -> SourceSignal {
        classify(&fill(coin, OrderSide::Sell, sz, 1.0, px, 0))
    }

    /// The source buys `sz` of a short of 1.0.
    fn short_reduces(coin: &str, sz: f64, px: f64) -> SourceSignal {
        classify(&fill(coin, OrderSide::Buy, sz, -1.0, px, 0))
    }

    /// The source turns a long of 1.0 into a short of 1.0 with one fill.
    fn long_to_short(coin: &str, age_ms: i64) -> SourceSignal {
        classify(&fill(coin, OrderSide::Sell, 2.0, 1.0, 60_000.0, age_ms))
    }

    fn input<'a>(
        world: &'a World,
        signal: &'a SourceSignal,
        market: Option<&'a MarketInfo>,
    ) -> MirrorInput<'a> {
        MirrorInput {
            task: &world.task,
            signal,
            source_leverage: Some(10),
            market,
            mid: Some(60_000.0),
            our_position: None,
            our_leverage: Some((false, 5)),
            free_margin: Some(1_000.0),
            total_margin_used: 0.0,
            foreign_position: false,
            open_blocked: None,
            limits: &world.limits,
            now_ms: NOW,
        }
    }

    #[test]
    fn the_default_limits_are_the_ones_of_the_design() {
        assert_eq!(
            Limits::default(),
            Limits {
                max_leverage: 20,
                total_margin_usdc: 300.0,
                max_signal_age_ms: 2_000,
                min_order_notional_usdc: 10.0,
            }
        );
    }

    #[test]
    fn every_skip_reason_has_a_stable_id() {
        let ids: Vec<&str> = [
            SkipReason::NotWatched,
            SkipReason::ForeignPosition,
            SkipReason::NoMarket,
            SkipReason::NoMid,
            SkipReason::SignalStale,
            SkipReason::NoSourceState,
            SkipReason::AlreadyOpen,
            SkipReason::SourceTooSmall,
            SkipReason::BelowMinNotional,
            SkipReason::MarginCap,
            SkipReason::InsufficientCollateral,
            SkipReason::IncreasesNotCopied,
            SkipReason::NoPosition,
            SkipReason::HeldByOtherTask,
            SkipReason::SideMismatch,
            SkipReason::BelowMinClose,
            SkipReason::StreamStale,
            SkipReason::StateStale,
            SkipReason::ExchangePaused,
        ]
        .iter()
        .map(|reason| reason.as_str())
        .collect();
        assert_eq!(
            ids,
            vec![
                "not_watched",
                "foreign_position",
                "no_market",
                "no_mid",
                "signal_stale",
                "no_source_state",
                "already_open",
                "source_too_small",
                "below_min_notional",
                "margin_cap",
                "insufficient_collateral",
                "increases_not_copied",
                "no_position",
                "held_by_other_task",
                "side_mismatch",
                "below_min_close",
                "stream_stale",
                "state_stale",
                "exchange_paused",
            ]
        );
        assert_eq!(
            serde_json::to_value(SkipReason::MarginCap).unwrap(),
            serde_json::json!("margin_cap")
        );
    }

    #[test]
    fn opening_copies_the_direction_with_the_sources_leverage_and_a_fixed_margin() {
        let world = world();
        let signal = long_open("BTC", 0.5, 60_000.0);
        let decision = decide(&input(&world, &signal, Some(&world.btc))).unwrap();
        assert_eq!(decision.open_skipped, None);
        assert_eq!(
            decision.steps,
            vec![
                Step::SetLeverage {
                    coin: "BTC".to_string(),
                    asset: 0,
                    leverage: 10,
                },
                Step::Open {
                    coin: "BTC".to_string(),
                    asset: 0,
                    side: OrderSide::Buy,
                    size: 0.00833,
                    price: 60_180.0,
                    leverage: 10,
                },
            ]
        );
    }

    #[test]
    fn opening_a_short_sells_and_the_price_moves_against_the_order() {
        let world = world();
        let signal = short_open("BTC", 0.5, 60_000.0);
        let decision = decide(&input(&world, &signal, Some(&world.btc))).unwrap();
        assert_eq!(
            decision.steps.last(),
            Some(&Step::Open {
                coin: "BTC".to_string(),
                asset: 0,
                side: OrderSide::Sell,
                size: 0.00833,
                price: 59_820.0,
                leverage: 10,
            })
        );
    }

    #[test]
    fn the_size_follows_the_decimals_of_the_market() {
        let world = world();
        let eth = long_open("ETH", 5.0, 1_500.0);
        let mut eth_input = input(&world, &eth, Some(&world.eth));
        eth_input.mid = Some(1_500.0);
        assert_eq!(
            decide(&eth_input).unwrap().steps.last(),
            Some(&Step::Open {
                coin: "ETH".to_string(),
                asset: 1,
                side: OrderSide::Buy,
                size: 0.3333,
                price: 1_504.5,
                leverage: 10,
            })
        );

        let sol = long_open("SOL", 500.0, 60.0);
        let mut sol_input = input(&world, &sol, Some(&world.sol));
        sol_input.mid = Some(60.0);
        sol_input.source_leverage = Some(20);
        assert_eq!(
            decide(&sol_input).unwrap().steps.last(),
            Some(&Step::Open {
                coin: "SOL".to_string(),
                asset: 5,
                side: OrderSide::Buy,
                size: 16.66,
                price: 60.18,
                leverage: 20,
            })
        );
    }

    #[test]
    fn the_leverage_of_the_source_is_capped_at_twenty_and_at_the_market() {
        let world = world();
        let thin_sol = market("SOL", 5, 2, 5);
        // The price of each market, so that the size does not round to zero.
        let cases = [
            ("BTC", &world.btc, 50, 20, 60_000.0),
            ("ETH", &world.eth, 25, 20, 1_500.0),
            ("SOL", &world.sol, 20, 20, 60.0),
            ("SOL", &thin_sol, 20, 5, 60.0),
        ];
        for (coin, market, source, expected, mid) in cases {
            let signal = long_open(coin, 10.0, mid);
            let mut open = input(&world, &signal, Some(market));
            open.source_leverage = Some(source);
            open.our_leverage = Some((false, 1));
            open.mid = Some(mid);
            let decision = decide(&open).unwrap();
            assert_eq!(
                decision.steps.first(),
                Some(&Step::SetLeverage {
                    coin: coin.to_string(),
                    asset: market.asset,
                    leverage: expected,
                }),
                "{coin} at {source}x"
            );
        }
    }

    #[test]
    fn a_task_can_cap_the_leverage_lower_than_the_global_limit() {
        let mut world = world();
        world.task.max_leverage = 3;
        let signal = long_open("BTC", 0.5, 60_000.0);
        let decision = decide(&input(&world, &signal, Some(&world.btc))).unwrap();
        assert_eq!(
            decision.steps.first(),
            Some(&Step::SetLeverage {
                coin: "BTC".to_string(),
                asset: 0,
                leverage: 3,
            })
        );
    }

    #[test]
    fn the_leverage_is_set_only_when_the_account_setting_differs() {
        let world = world();
        let signal = long_open("BTC", 0.5, 60_000.0);
        for (setting, expected) in [
            (Some((false, 10)), false),
            (Some((true, 10)), true),
            (Some((false, 20)), true),
            (None, true),
        ] {
            let mut open = input(&world, &signal, Some(&world.btc));
            open.our_leverage = setting;
            let steps = decide(&open).unwrap().steps;
            assert_eq!(
                steps.first() == Some(&Step::SetLeverage {
                    coin: "BTC".to_string(),
                    asset: 0,
                    leverage: 10,
                }),
                expected,
                "{setting:?}"
            );
            assert_eq!(steps.len(), if expected { 2 } else { 1 });
        }
    }

    #[test]
    fn a_market_outside_the_whitelist_is_not_copied() {
        let world = world();
        let signal = long_open("DOGE", 100_000.0, 0.1);
        assert_eq!(
            decide(&input(&world, &signal, Some(&world.btc))),
            Err(SkipReason::NotWatched)
        );
    }

    #[test]
    fn a_position_screeny_did_not_open_is_never_touched() {
        let world = world();
        let open = long_open("BTC", 0.5, 60_000.0);
        let mut foreign = input(&world, &open, Some(&world.btc));
        foreign.foreign_position = true;
        assert_eq!(decide(&foreign), Err(SkipReason::ForeignPosition));

        let close = long_reduces("BTC", 1.0, 60_000.0);
        let mut foreign = input(&world, &close, Some(&world.btc));
        foreign.our_position = Some(&world.long);
        foreign.foreign_position = true;
        assert_eq!(decide(&foreign), Err(SkipReason::ForeignPosition));
    }

    #[test]
    fn without_a_market_or_a_price_nothing_is_done() {
        let world = world();
        let signal = long_open("BTC", 0.5, 60_000.0);
        assert_eq!(
            decide(&input(&world, &signal, None)),
            Err(SkipReason::NoMarket)
        );
        let mut no_price = input(&world, &signal, Some(&world.btc));
        no_price.mid = None;
        assert_eq!(decide(&no_price), Err(SkipReason::NoMid));

        let close = long_reduces("BTC", 1.0, 60_000.0);
        let mut no_price = input(&world, &close, Some(&world.btc));
        no_price.our_position = Some(&world.long);
        no_price.mid = None;
        assert_eq!(decide(&no_price), Err(SkipReason::NoMid));
    }

    #[test]
    fn an_opening_signal_that_is_too_old_is_not_followed_but_a_close_always_is() {
        let world = world();
        let old = classify(&fill("BTC", OrderSide::Buy, 0.5, 0.0, 60_000.0, 5_000));
        assert_eq!(
            decide(&input(&world, &old, Some(&world.btc))),
            Err(SkipReason::SignalStale)
        );

        let old_close = classify(&fill("BTC", OrderSide::Sell, 1.0, 1.0, 60_000.0, 5_000));
        let mut closing = input(&world, &old_close, Some(&world.btc));
        closing.our_position = Some(&world.long);
        assert_eq!(
            decide(&closing).unwrap().steps,
            vec![Step::Close {
                coin: "BTC".to_string(),
                asset: 0,
                side: OrderSide::Sell,
                size: 0.00833,
                price: 59_400.0,
            }]
        );
    }

    #[test]
    fn without_the_leverage_of_the_source_nothing_is_opened() {
        let world = world();
        let signal = long_open("BTC", 0.5, 60_000.0);
        let mut unknown = input(&world, &signal, Some(&world.btc));
        unknown.source_leverage = None;
        assert_eq!(decide(&unknown), Err(SkipReason::NoSourceState));
    }

    #[test]
    fn a_market_screeny_already_holds_a_position_in_is_not_opened_again() {
        let world = world();
        let signal = long_open("BTC", 0.5, 60_000.0);
        let mut held = input(&world, &signal, Some(&world.btc));
        held.our_position = Some(&world.long);
        assert_eq!(decide(&held), Err(SkipReason::AlreadyOpen));

        let mut held = input(&world, &signal, Some(&world.btc));
        held.our_position = Some(&world.short);
        assert_eq!(decide(&held), Err(SkipReason::AlreadyOpen));
    }

    /// A position in a market both tasks watch, opened by the other task.
    fn position_of_another_task(position: &PerpsPosition) -> PerpsPosition {
        PerpsPosition {
            task_id: 2,
            ..position.clone()
        }
    }

    #[test]
    fn a_close_from_another_task_leaves_the_position_alone() {
        let world = world();
        let foreign = position_of_another_task(&world.long);
        for signal in [
            long_reduces("BTC", 1.0, 60_000.0),
            long_reduces("BTC", 0.4, 60_000.0),
        ] {
            let mut held = input(&world, &signal, Some(&world.btc));
            held.our_position = Some(&foreign);
            assert_eq!(
                decide(&held),
                Err(SkipReason::HeldByOtherTask),
                "sold {}",
                signal.fill.sz
            );
        }
    }

    #[test]
    fn a_flip_from_another_task_neither_closes_nor_opens() {
        let world = world();
        let foreign = position_of_another_task(&world.long);
        let signal = long_to_short("BTC", 0);
        let mut held = input(&world, &signal, Some(&world.btc));
        held.our_position = Some(&foreign);
        assert_eq!(decide(&held), Err(SkipReason::AlreadyOpen));
    }

    #[test]
    fn a_source_position_below_the_minimum_size_is_not_copied() {
        let world = world();
        let signal = long_open("BTC", 0.001, 50_000.0);
        assert_eq!(
            decide(&input(&world, &signal, Some(&world.btc))),
            Err(SkipReason::SourceTooSmall)
        );
    }

    #[test]
    fn an_order_below_the_minimum_value_is_not_sent() {
        let mut world = world();
        world.task.margin_per_trade_usdc = 5.0;
        let signal = long_open("BTC", 0.5, 60_000.0);
        let mut tiny = input(&world, &signal, Some(&world.btc));
        tiny.source_leverage = Some(1);
        assert_eq!(decide(&tiny), Err(SkipReason::BelowMinNotional));
    }

    #[test]
    fn the_total_margin_of_all_positions_is_capped() {
        let world = world();
        let signal = long_open("BTC", 0.5, 60_000.0);
        let mut full = input(&world, &signal, Some(&world.btc));
        full.total_margin_used = 280.0;
        assert_eq!(decide(&full), Err(SkipReason::MarginCap));

        // Exactly at the cap is still allowed: 250 used plus 50 for this position.
        full.total_margin_used = 250.0;
        assert!(decide(&full).is_ok());
    }

    #[test]
    fn the_free_margin_of_the_account_must_cover_the_position() {
        let world = world();
        let signal = long_open("BTC", 0.5, 60_000.0);
        let mut poor = input(&world, &signal, Some(&world.btc));
        poor.free_margin = Some(30.0);
        assert_eq!(decide(&poor), Err(SkipReason::InsufficientCollateral));

        poor.free_margin = None;
        assert_eq!(decide(&poor), Err(SkipReason::InsufficientCollateral));
    }

    #[test]
    fn a_larger_source_position_is_not_copied() {
        let world = world();
        let signal = classify(&fill("BTC", OrderSide::Buy, 0.5, 1.0, 60_000.0, 0));
        assert_eq!(
            decide(&input(&world, &signal, Some(&world.btc))),
            Err(SkipReason::IncreasesNotCopied)
        );
    }

    #[test]
    fn a_partial_close_of_the_source_closes_the_same_share_of_our_position() {
        let world = world();
        let signal = long_reduces("BTC", 0.5, 60_000.0);
        let mut reducing = input(&world, &signal, Some(&world.btc));
        reducing.our_position = Some(&world.long);
        assert_eq!(
            decide(&reducing).unwrap().steps,
            vec![Step::Close {
                coin: "BTC".to_string(),
                asset: 0,
                side: OrderSide::Sell,
                size: 0.00416,
                price: 59_400.0,
            }]
        );
    }

    #[test]
    fn a_partial_close_of_a_short_buys_it_back() {
        let world = world();
        let signal = short_reduces("BTC", 0.25, 60_000.0);
        let mut reducing = input(&world, &signal, Some(&world.btc));
        reducing.our_position = Some(&world.short);
        assert_eq!(
            decide(&reducing).unwrap().steps,
            vec![Step::Close {
                coin: "BTC".to_string(),
                asset: 0,
                side: OrderSide::Buy,
                size: 0.00208,
                price: 60_600.0,
            }]
        );
    }

    #[test]
    fn a_source_remainder_below_the_minimum_size_counts_as_closed() {
        let world = world();
        // 0.001 BTC are left, worth 60 USDC.
        let signal = long_reduces("BTC", 0.999, 60_000.0);
        let mut reducing = input(&world, &signal, Some(&world.btc));
        reducing.our_position = Some(&world.long);
        assert_eq!(
            decide(&reducing).unwrap().steps,
            vec![Step::Close {
                coin: "BTC".to_string(),
                asset: 0,
                side: OrderSide::Sell,
                size: 0.00833,
                price: 59_400.0,
            }]
        );
    }

    #[test]
    fn a_partial_close_that_would_send_or_leave_less_than_ten_dollars_waits() {
        let world = world();
        // One percent of the position: the order would be worth 4.80 USDC.
        let sliver = long_reduces("BTC", 0.01, 60_000.0);
        let mut reducing = input(&world, &sliver, Some(&world.btc));
        reducing.our_position = Some(&world.long);
        assert_eq!(decide(&reducing), Err(SkipReason::BelowMinClose));

        // Eighty percent of a position worth 16.20 USDC: the order is worth 12.60
        // USDC, the remainder 3.60.
        let small = position(PositionSide::Long, 0.00027);
        let most = long_reduces("BTC", 0.8, 60_000.0);
        let mut reducing = input(&world, &most, Some(&world.btc));
        reducing.our_position = Some(&small);
        assert_eq!(decide(&reducing), Err(SkipReason::BelowMinClose));
    }

    #[test]
    fn a_full_close_closes_the_whole_position() {
        let world = world();
        let signal = long_reduces("BTC", 1.0, 60_000.0);
        let mut closing = input(&world, &signal, Some(&world.btc));
        closing.our_position = Some(&world.long);
        let decision = decide(&closing).unwrap();
        assert_eq!(decision.open_skipped, None);
        assert_eq!(
            decision.steps,
            vec![Step::Close {
                coin: "BTC".to_string(),
                asset: 0,
                side: OrderSide::Sell,
                size: 0.00833,
                price: 59_400.0,
            }]
        );
    }

    #[test]
    fn closing_without_a_position_of_our_own_does_nothing() {
        let world = world();
        let signal = long_reduces("BTC", 1.0, 60_000.0);
        assert_eq!(
            decide(&input(&world, &signal, Some(&world.btc))),
            Err(SkipReason::NoPosition)
        );
    }

    #[test]
    fn the_opposite_direction_is_left_to_the_reconciler() {
        let world = world();
        let signal = long_reduces("BTC", 0.5, 60_000.0);
        let mut against = input(&world, &signal, Some(&world.btc));
        against.our_position = Some(&world.short);
        assert_eq!(decide(&against), Err(SkipReason::SideMismatch));
    }

    #[test]
    fn a_flip_closes_the_old_position_and_opens_the_new_one() {
        let world = world();
        let signal = long_to_short("BTC", 0);
        let mut flipping = input(&world, &signal, Some(&world.btc));
        flipping.our_position = Some(&world.long);
        let decision = decide(&flipping).unwrap();
        assert_eq!(decision.open_skipped, None);
        assert_eq!(
            decision.steps,
            vec![
                Step::Close {
                    coin: "BTC".to_string(),
                    asset: 0,
                    side: OrderSide::Sell,
                    size: 0.00833,
                    price: 59_400.0,
                },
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
                    price: 59_820.0,
                    leverage: 10,
                },
            ]
        );
    }

    #[test]
    fn a_flip_without_a_position_of_our_own_is_an_opening() {
        let world = world();
        let signal = long_to_short("BTC", 0);
        let decision = decide(&input(&world, &signal, Some(&world.btc))).unwrap();
        assert_eq!(
            decision.steps,
            vec![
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
                    price: 59_820.0,
                    leverage: 10,
                },
            ]
        );
    }

    #[test]
    fn an_old_flip_still_closes_but_does_not_open() {
        let world = world();
        let signal = long_to_short("BTC", 5_000);
        let mut flipping = input(&world, &signal, Some(&world.btc));
        flipping.our_position = Some(&world.long);
        let decision = decide(&flipping).unwrap();
        assert_eq!(decision.open_skipped, Some(SkipReason::SignalStale));
        assert_eq!(
            decision.steps,
            vec![Step::Close {
                coin: "BTC".to_string(),
                asset: 0,
                side: OrderSide::Sell,
                size: 0.00833,
                price: 59_400.0,
            }]
        );
    }

    #[test]
    fn a_flip_closes_even_when_the_new_position_may_not_be_opened() {
        let world = world();
        let signal = long_to_short("BTC", 0);
        let mut flipping = input(&world, &signal, Some(&world.btc));
        flipping.our_position = Some(&world.long);
        flipping.total_margin_used = 280.0;
        let decision = decide(&flipping).unwrap();
        assert_eq!(decision.open_skipped, Some(SkipReason::MarginCap));
        assert_eq!(decision.steps.len(), 1);
        assert!(matches!(decision.steps[0], Step::Close { .. }));
    }

    #[test]
    fn a_flip_of_a_position_worth_less_than_ten_dollars_is_not_traded() {
        let world = world();
        let dust = position(PositionSide::Long, 0.0001);
        let signal = long_to_short("BTC", 0);
        let mut flipping = input(&world, &signal, Some(&world.btc));
        flipping.our_position = Some(&dust);
        assert_eq!(decide(&flipping), Err(SkipReason::BelowMinClose));
    }

    #[test]
    fn a_flip_screeny_already_stands_in_does_nothing() {
        let world = world();
        let signal = long_to_short("BTC", 0);
        let mut flipping = input(&world, &signal, Some(&world.btc));
        flipping.our_position = Some(&world.short);
        assert_eq!(decide(&flipping), Err(SkipReason::AlreadyOpen));
    }

    #[test]
    fn a_blocked_opening_is_refused_with_the_reason() {
        let world = world();
        let signal = long_open("BTC", 0.5, 60_000.0);
        let mut blocked = input(&world, &signal, Some(&world.btc));
        blocked.open_blocked = Some(SkipReason::StreamStale);
        assert_eq!(decide(&blocked), Err(SkipReason::StreamStale));

        // A flip without a position of our own is an opening as well.
        let turn = long_to_short("BTC", 0);
        let mut blocked = input(&world, &turn, Some(&world.btc));
        blocked.open_blocked = Some(SkipReason::ExchangePaused);
        assert_eq!(decide(&blocked), Err(SkipReason::ExchangePaused));
    }

    #[test]
    fn a_blocked_flip_still_closes() {
        let world = world();
        let signal = long_to_short("BTC", 0);
        let mut blocked = input(&world, &signal, Some(&world.btc));
        blocked.our_position = Some(&world.long);
        blocked.open_blocked = Some(SkipReason::StateStale);
        let decision = decide(&blocked).unwrap();
        assert_eq!(decision.open_skipped, Some(SkipReason::StateStale));
        assert_eq!(
            decision.steps,
            vec![Step::Close {
                coin: "BTC".to_string(),
                asset: 0,
                side: OrderSide::Sell,
                size: 0.00833,
                price: 59_400.0,
            }]
        );
    }

    #[test]
    fn a_blocked_reduction_still_closes() {
        let world = world();
        let signal = long_reduces("BTC", 0.5, 60_000.0);
        let mut blocked = input(&world, &signal, Some(&world.btc));
        blocked.our_position = Some(&world.long);
        blocked.open_blocked = Some(SkipReason::ExchangePaused);
        let decision = decide(&blocked).unwrap();
        assert_eq!(decision.open_skipped, None);
        assert_eq!(
            decision.steps,
            vec![Step::Close {
                coin: "BTC".to_string(),
                asset: 0,
                side: OrderSide::Sell,
                size: 0.00416,
                price: 59_400.0,
            }]
        );
    }
}
