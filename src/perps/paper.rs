// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! The dry run: what the mirror decided is booked as if it had filled, at the
//! current mid price. No order is sent and no key is touched.

use super::actions::new_cloid;
use super::book::PerpsBook;
use super::executor::{book_closing, book_closing_with_reason, book_opening, ExecutionReport};
use super::mirror::Step;
use super::state::SharedState;
use super::types::{OrderSide, PerpsPosition, PerpsTask, SourceSignal};
use crate::trader::paper::TradingMode;

/// Carry out `steps` as if every order filled at the current mid price, and write
/// what they did into the book. `at_ms` is the time the fills are recorded with.
pub async fn run_paper(
    book: &PerpsBook,
    state: &SharedState,
    task: &PerpsTask,
    signal: &SourceSignal,
    steps: &[Step],
    at_ms: i64,
) -> ExecutionReport {
    let mut report = ExecutionReport::default();
    if task.mode != TradingMode::Paper {
        report.error = Some("a paper run needs a task that is set to paper".to_string());
        return report;
    }
    for step in steps {
        match step {
            // Nothing to set: the leverage of a paper position is only written.
            Step::SetLeverage { .. } => report.steps_done += 1,
            Step::Open {
                coin,
                side,
                size,
                price,
                leverage,
                ..
            } => match paper_open(book, state, task, signal, coin, *side, *size, *price, *leverage, at_ms).await {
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
                side,
                size,
                price,
                ..
            } => match paper_close(book, state, task, coin, *side, *size, *price, at_ms).await {
                // Nothing to close.
                Ok(None) => {}
                Ok(Some(closed)) => {
                    report.closed = Some(closed);
                    report.steps_done += 1;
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

/// Book an opening that fills completely at the current mid price.
#[allow(clippy::too_many_arguments)]
async fn paper_open(
    book: &PerpsBook,
    state: &SharedState,
    task: &PerpsTask,
    signal: &SourceSignal,
    coin: &str,
    side: OrderSide,
    size: f64,
    price: f64,
    leverage: u32,
    at_ms: i64,
) -> Result<(f64, f64), String> {
    if book
        .position_for_coin(coin, task.mode)
        .await
        .map_err(|error| format!("the book could not be read: {error}"))?
        .is_some()
    {
        return Err(format!("{coin} already has an open position"));
    }
    let price = paper_price(state, coin, price);
    let position = book_opening(
        book,
        task,
        signal,
        coin,
        side,
        size,
        price,
        leverage,
        new_cloid(),
        None,
        at_ms,
    )
    .await?;
    Ok((position.size, position.entry_px))
}

/// Book a close that fills completely at the current mid price. `Ok(None)` means
/// there was no position to close.
async fn paper_close(
    book: &PerpsBook,
    state: &SharedState,
    task: &PerpsTask,
    coin: &str,
    side: OrderSide,
    size: f64,
    price: f64,
    at_ms: i64,
) -> Result<Option<(f64, f64)>, String> {
    let Some(position) = book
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
    let price = paper_price(state, coin, price);
    let filled = size.min(position.size);
    book_closing(
        book,
        task,
        &position,
        side,
        filled,
        price,
        new_cloid(),
        None,
        at_ms,
        size >= position.size,
    )
    .await?;
    Ok(Some((filled, price)))
}

/// Close the whole of `position` in the dry run, for a reason of its own, at the
/// current mid price. `Ok(false)`: the position is not in the book any more.
/// Without a current price nothing is booked.
pub async fn close_whole(
    book: &PerpsBook,
    state: &SharedState,
    task: &PerpsTask,
    position: &PerpsPosition,
    reason: &str,
    at_ms: i64,
) -> Result<bool, String> {
    if task.mode != TradingMode::Paper || position.mode != TradingMode::Paper {
        return Err(
            "a whole close in the dry run needs a task and a position that are set to paper"
                .to_string(),
        );
    }
    let Some(mid) = state
        .mid(&position.coin)
        .filter(|mid| mid.is_finite() && *mid > 0.0)
    else {
        return Err(format!("{} has no current price to close at", position.coin));
    };
    // The position has to be in the book still, and it has to be the same one.
    let Some(current) = book
        .position_for_coin(&position.coin, TradingMode::Paper)
        .await
        .map_err(|error| format!("the book could not be read: {error}"))?
        .filter(|current| current.id == position.id)
    else {
        return Ok(false);
    };
    let reason = current.close_reason.as_deref().unwrap_or(reason);
    book_closing_with_reason(
        book,
        task,
        &current,
        current.side.closing_order_side(),
        current.size,
        mid,
        new_cloid(),
        None,
        at_ms,
        true,
        reason,
    )
    .await?;
    Ok(true)
}

/// The price a paper fill happens at: the current mid, or the limit price of the
/// step when no mid is known.
fn paper_price(state: &SharedState, coin: &str, step_price: f64) -> f64 {
    match state.mid(coin) {
        Some(mid) if mid.is_finite() && mid > 0.0 => mid,
        _ => step_price,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::perps::info::MarketInfo;
    use crate::perps::types::{PerpsPosition, PositionSide, PositionStatus, SignalKind, SourceFill};

    const NOW: i64 = 1_700_000_000_500;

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
            mode: TradingMode::Paper,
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

    fn position(side: PositionSide) -> PerpsPosition {
        PerpsPosition {
            id: 0,
            task_id: 1,
            coin: "BTC".to_string(),
            side,
            size: 0.00833,
            entry_px: 60000.0,
            leverage: 10,
            margin_usdc: 49.98,
            mode: TradingMode::Paper,
            status: PositionStatus::Open,
            close_reason: None,
            opened_at_ms: 1_700_000_000_000,
            closed_at_ms: None,
            source_tid: 987,
        }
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

    #[tokio::test]
    async fn an_opening_is_booked_at_the_current_mid_with_the_taker_fee() {
        let (_directory, book) = new_book();

        let report = run_paper(
            &book,
            &state_with_btc_mid(60000.0),
            &task(),
            &signal(),
            &[open_step()],
            NOW,
        )
        .await;

        assert_eq!(report.steps_done, 1);
        assert_eq!(report.opened, Some((0.00833, 60000.0)));
        assert_eq!(report.closed, None);
        assert!(!report.pending_close);
        assert_eq!(report.error, None);

        let position = book
            .position_for_coin("BTC", TradingMode::Paper)
            .await
            .unwrap()
            .expect("the position is booked");
        assert_eq!(position.side, PositionSide::Long);
        assert_eq!((position.size, position.entry_px), (0.00833, 60000.0));
        assert_eq!(position.leverage, 10);
        assert_near(position.margin_usdc, 0.00833 * 60000.0 / 10.0);
        assert_eq!(position.mode, TradingMode::Paper);
        assert_eq!(position.status, PositionStatus::Open);
        assert_eq!(position.opened_at_ms, NOW);
        assert_eq!(position.source_tid, 987);

        let fills = book.fills(10).await.unwrap();
        assert_eq!(fills.len(), 1);
        assert_eq!((fills[0].size, fills[0].price), (0.00833, 60000.0));
        assert_near(fills[0].fee_usdc, 0.00833 * 60000.0 * 0.00045);
        assert_eq!(fills[0].realized_pnl_usdc, 0.0);
        assert!(!fills[0].reduce_only);
        assert_eq!(fills[0].oid, None);
        assert_eq!(fills[0].mode, TradingMode::Paper);
        assert_eq!(fills[0].at_ms, NOW);
    }

    #[tokio::test]
    async fn without_a_current_price_the_limit_price_of_the_step_is_used() {
        let (_directory, book) = new_book();

        let report = run_paper(
            &book,
            &SharedState::new(),
            &task(),
            &signal(),
            &[open_step()],
            NOW,
        )
        .await;

        assert_eq!(report.opened, Some((0.00833, 60180.0)));
        let position = book
            .position_for_coin("BTC", TradingMode::Paper)
            .await
            .unwrap()
            .expect("the position is booked");
        assert_eq!(position.entry_px, 60180.0);
    }

    #[tokio::test]
    async fn a_close_computes_the_gain_of_a_long_and_the_loss_of_a_short() {
        let (_directory, book) = new_book();
        book.insert_position(position(PositionSide::Long)).await.unwrap();

        let report = run_paper(
            &book,
            &state_with_btc_mid(61000.0),
            &task(),
            &signal(),
            &[close_step(0.00833)],
            NOW,
        )
        .await;

        assert_eq!(report.steps_done, 1);
        assert_eq!(report.opened, None);
        assert_eq!(report.closed, Some((0.00833, 61000.0)));
        assert!(!report.pending_close);
        assert_eq!(report.error, None);
        assert!(book
            .position_for_coin("BTC", TradingMode::Paper)
            .await
            .unwrap()
            .is_none());
        let closed = &book.positions(Some(TradingMode::Paper), 10).await.unwrap()[0];
        assert_eq!(closed.status, PositionStatus::Closed);
        assert_eq!(closed.close_reason.as_deref(), Some("source"));
        assert_eq!(closed.closed_at_ms, Some(NOW));
        assert_eq!(closed.size, 0.0);

        let fills = book.fills(10).await.unwrap();
        assert_eq!(fills.len(), 1);
        assert_near(fills[0].realized_pnl_usdc, 8.33);
        assert_near(fills[0].fee_usdc, 0.00833 * 61000.0 * 0.00045);
        assert!(fills[0].reduce_only);
        assert_eq!(fills[0].oid, None);
        assert_eq!(fills[0].at_ms, NOW);

        let (_directory, book) = new_book();
        book.insert_position(position(PositionSide::Short)).await.unwrap();
        let buy_back = Step::Close {
            coin: "BTC".to_string(),
            asset: 0,
            side: OrderSide::Buy,
            size: 0.00833,
            price: 60600.0,
        };

        let report = run_paper(
            &book,
            &state_with_btc_mid(61000.0),
            &task(),
            &signal(),
            &[buy_back],
            NOW,
        )
        .await;

        assert_eq!(report.steps_done, 1);
        assert_eq!(report.closed, Some((0.00833, 61000.0)));
        let fills = book.fills(10).await.unwrap();
        assert_near(fills[0].realized_pnl_usdc, -8.33);
    }

    #[tokio::test]
    async fn a_partial_close_leaves_the_rest_open() {
        let (_directory, book) = new_book();
        book.insert_position(position(PositionSide::Long)).await.unwrap();

        let report = run_paper(
            &book,
            &state_with_btc_mid(59500.0),
            &task(),
            &signal(),
            &[close_step(0.00416)],
            NOW,
        )
        .await;

        assert_eq!(report.steps_done, 1);
        assert_eq!(report.closed, Some((0.00416, 59500.0)));
        assert!(!report.pending_close);
        assert_eq!(report.error, None);
        let position = book
            .position_for_coin("BTC", TradingMode::Paper)
            .await
            .unwrap()
            .expect("the rest of the position is still open");
        assert_near(position.size, 0.00417);
        assert_near(position.margin_usdc, 49.98 * 0.00417 / 0.00833);
        assert_eq!(position.status, PositionStatus::Open);
        assert_eq!(position.close_reason, None);
        assert_eq!(position.closed_at_ms, None);
    }

    #[tokio::test]
    async fn a_close_without_a_position_does_nothing_and_one_against_it_is_an_error() {
        let (_directory, book) = new_book();

        let report = run_paper(
            &book,
            &state_with_btc_mid(59000.0),
            &task(),
            &signal(),
            &[close_step(0.00833)],
            NOW,
        )
        .await;

        assert_eq!(report.steps_done, 0);
        assert_eq!(report.closed, None);
        assert!(!report.pending_close);
        assert_eq!(report.error, None);
        assert!(book.fills(10).await.unwrap().is_empty());

        book.insert_position(position(PositionSide::Long)).await.unwrap();
        let against = Step::Close {
            coin: "BTC".to_string(),
            asset: 0,
            side: OrderSide::Buy,
            size: 0.00833,
            price: 60600.0,
        };

        let report = run_paper(
            &book,
            &state_with_btc_mid(59000.0),
            &task(),
            &signal(),
            &[against],
            NOW,
        )
        .await;

        assert_eq!(report.steps_done, 0);
        assert!(report.error.is_some());
        assert!(book.fills(10).await.unwrap().is_empty());
        let position = book
            .position_for_coin("BTC", TradingMode::Paper)
            .await
            .unwrap()
            .expect("the position is untouched");
        assert_eq!(position.size, 0.00833);
        assert_eq!(position.status, PositionStatus::Open);
    }

    #[tokio::test]
    async fn a_turn_closes_the_old_side_and_opens_the_new_one() {
        let (_directory, book) = new_book();
        book.insert_position(position(PositionSide::Long)).await.unwrap();
        let steps = [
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
        ];

        let report = run_paper(
            &book,
            &state_with_btc_mid(59000.0),
            &task(),
            &signal(),
            &steps,
            NOW,
        )
        .await;

        assert_eq!(report.steps_done, 3);
        assert_eq!(report.closed, Some((0.00833, 59000.0)));
        assert_eq!(report.opened, Some((0.00833, 59000.0)));
        assert_eq!(report.error, None);
        let open = book
            .position_for_coin("BTC", TradingMode::Paper)
            .await
            .unwrap()
            .expect("the new position is booked");
        assert_eq!(open.side, PositionSide::Short);
        assert_eq!(open.entry_px, 59000.0);
        assert_eq!(open.leverage, 10);
        let all = book.positions(Some(TradingMode::Paper), 10).await.unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[1].status, PositionStatus::Closed);
        assert_eq!(all[1].close_reason.as_deref(), Some("source"));
    }

    #[tokio::test]
    async fn an_opening_for_a_market_that_is_already_open_is_not_booked_twice() {
        let (_directory, book) = new_book();
        book.insert_position(position(PositionSide::Long)).await.unwrap();

        let report = run_paper(
            &book,
            &state_with_btc_mid(60000.0),
            &task(),
            &signal(),
            &[open_step()],
            NOW,
        )
        .await;

        assert_eq!(report.steps_done, 0);
        assert_eq!(report.opened, None);
        assert!(report.error.is_some());
        let open = book.open_positions(Some(TradingMode::Paper)).await.unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].entry_px, 60000.0);
        assert!(book.fills(10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_paper_run_refuses_a_task_that_is_not_set_to_paper() {
        let (_directory, book) = new_book();
        let mut task = task();
        task.mode = TradingMode::Live;

        let report = run_paper(
            &book,
            &state_with_btc_mid(60000.0),
            &task,
            &signal(),
            &[open_step()],
            NOW,
        )
        .await;

        assert_eq!(report.steps_done, 0);
        assert!(report.error.is_some());
        assert!(book.open_positions(None).await.unwrap().is_empty());
        assert!(book.fills(10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_whole_position_can_be_closed_with_a_reason_of_its_own() {
        let (_directory, book) = new_book();
        let stored = book
            .insert_position(position(PositionSide::Long))
            .await
            .unwrap();

        let closed = close_whole(
            &book,
            &state_with_btc_mid(61000.0),
            &task(),
            &stored,
            "source_flat",
            NOW,
        )
        .await
        .expect("the close is booked");

        assert!(closed);
        assert!(book
            .position_for_coin("BTC", TradingMode::Paper)
            .await
            .unwrap()
            .is_none());
        let all = book.positions(Some(TradingMode::Paper), 10).await.unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, stored.id);
        assert_eq!(all[0].status, PositionStatus::Closed);
        assert_eq!(all[0].close_reason.as_deref(), Some("source_flat"));
        assert_eq!(all[0].closed_at_ms, Some(NOW));
        assert_eq!(all[0].size, 0.0);
        let fills = book.fills(10).await.unwrap();
        assert_eq!(fills.len(), 1);
        assert_eq!((fills[0].size, fills[0].price), (0.00833, 61000.0));
        assert_near(fills[0].realized_pnl_usdc, 8.33);
        assert!(fills[0].reduce_only);
    }

    #[tokio::test]
    async fn a_whole_close_needs_a_price_a_position_and_a_paper_task() {
        let (_directory, book) = new_book();
        let stored = book
            .insert_position(position(PositionSide::Short))
            .await
            .unwrap();

        let error = close_whole(&book, &SharedState::new(), &task(), &stored, "manual", NOW)
            .await
            .expect_err("without a price nothing is booked");
        assert!(error.contains("BTC"), "{error}");
        assert_eq!(
            book.position_for_coin("BTC", TradingMode::Paper)
                .await
                .unwrap(),
            Some(stored.clone())
        );

        // The position is not in the book any more.
        let mut unknown = stored.clone();
        unknown.id = stored.id + 1000;
        assert!(!close_whole(
            &book,
            &state_with_btc_mid(61000.0),
            &task(),
            &unknown,
            "manual",
            NOW
        )
        .await
        .expect("nothing is booked"));
        assert!(book.fills(10).await.unwrap().is_empty());

        let mut live_task = task();
        live_task.mode = TradingMode::Live;
        let error = close_whole(
            &book,
            &state_with_btc_mid(61000.0),
            &live_task,
            &stored,
            "manual",
            NOW,
        )
        .await
        .expect_err("a live position is not closed as a paper close");
        assert!(error.contains("paper"), "{error}");
        assert_eq!(
            book.position_for_coin("BTC", TradingMode::Paper)
                .await
                .unwrap(),
            Some(stored)
        );
    }
}
