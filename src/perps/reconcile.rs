// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! What the book believes about open positions, compared with what the exchange and
//! the sources really show.
//!
//! Two independent comparisons:
//!
//! - [`reconcile_positions`] compares the live positions of the book with the user's
//!   own account. A position the exchange no longer has was closed outside Screeny
//!   (by hand or by liquidation) and is booked as closed. A position whose size
//!   differs follows the exchange. A position on the exchange that is not in the book
//!   is never touched.
//! - [`close_orphans`] compares the open positions of the book with their sources. A
//!   position whose source no longer holds the market in the same direction is handed
//!   to `close`; what the close does is the caller's business.

use std::future::Future;

use crate::trader::paper::TradingMode;

use super::book::PerpsBook;
use super::info::AccountState;
use super::limits::STATE_MAX_AGE_MS;
use super::state::SharedState;
use super::types::{PerpsPosition, PositionSide, PositionStatus};

/// Why a position was booked as closed without Screeny having closed it.
const EXTERNAL: &str = "external";

/// Sizes are compared up to this difference: the exchange reports them with the
/// decimals of the market, the book keeps what it was told.
const SIZE_TOLERANCE: f64 = 1e-9;

/// Compare the live positions of the book with `account` and write down what the
/// exchange shows. Returns one message per position it changed.
///
/// Only live positions are compared; paper positions do not exist on the exchange.
/// A position is left alone when `account` was fetched before the position was
/// booked: such a state cannot know the position yet.
///
/// A position whose close is pending (`Closing`) is only checked for existence: its
/// retries deal with the size.
pub async fn reconcile_positions(
    book: &PerpsBook,
    account: &AccountState,
    now_ms: i64,
) -> Result<Vec<String>, String> {
    let positions = book
        .open_positions(Some(TradingMode::Live))
        .await
        .map_err(|error| format!("the open positions could not be read: {error}"))?;
    let mut messages = Vec::new();
    let mut failures = Vec::new();
    for position in positions {
        if account.fetched_at_ms < position.opened_at_ms {
            continue;
        }
        let on_exchange = account
            .position(&position.coin)
            .filter(|exchange| exchange.szi != 0.0);
        let outcome = match on_exchange {
            None => {
                close_externally(book, position, now_ms, "no longer on the exchange").await
            }
            Some(exchange) if PositionSide::from_signed(exchange.szi) != Some(position.side) => {
                close_externally(
                    book,
                    position,
                    now_ms,
                    "the exchange reports the opposite direction, \
                     the position there is left alone",
                )
                .await
            }
            Some(exchange)
                if position.status == PositionStatus::Open
                    && position.size > 0.0
                    && (position.size - exchange.szi.abs()).abs() > SIZE_TOLERANCE =>
            {
                follow_exchange(book, position, exchange.szi.abs()).await
            }
            Some(_) => continue,
        };
        match outcome {
            Ok(message) => messages.push(message),
            Err(failure) => failures.push(failure),
        }
    }
    if failures.is_empty() {
        Ok(messages)
    } else {
        Err(failures.join("; "))
    }
}

/// Book `position` as closed: the exchange does not have it any more, and Screeny
/// did not close it. No fill is recorded, because the price of that close is not
/// known.
async fn close_externally(
    book: &PerpsBook,
    mut position: PerpsPosition,
    now_ms: i64,
    because: &str,
) -> Result<String, String> {
    let label = format!("{} #{}", position.coin, position.id);
    position.status = PositionStatus::Closed;
    position.size = 0.0;
    position.margin_usdc = 0.0;
    position.close_reason = Some(EXTERNAL.to_string());
    position.closed_at_ms = Some(now_ms);
    match book.update_position(position).await {
        Ok(true) => Ok(format!("{label}: {because}; booked as closed ({EXTERNAL})")),
        Ok(false) => Err(format!("{label}: the position could not be updated")),
        Err(error) => Err(format!("{label}: the position could not be updated: {error}")),
    }
}

/// Give the book's position the size the exchange reports. The margin follows in
/// the same share, so that the leverage of the position stays what it was.
async fn follow_exchange(
    book: &PerpsBook,
    mut position: PerpsPosition,
    size: f64,
) -> Result<String, String> {
    let label = format!("{} #{}", position.coin, position.id);
    let previous = position.size;
    position.margin_usdc *= size / previous;
    position.size = size;
    match book.update_position(position).await {
        Ok(true) => Ok(format!("{label}: size follows the exchange, {previous} -> {size}")),
        Ok(false) => Err(format!("{label}: the position could not be updated")),
        Err(error) => Err(format!("{label}: the position could not be updated: {error}")),
    }
}

/// Hand every open position whose source no longer holds the market in the same
/// direction to `close`, together with the current price of its market. Returns how
/// many positions were handed over.
///
/// A position is left alone when
///
/// - its task is paused or gone: a paused task is not acted on,
/// - the state of its source is missing, older than 30 seconds, or was fetched
///   before the position was booked: such a state cannot know the position,
/// - its market has no usable price,
/// - its close is already pending (`Closing`): the caller retries those.
///
/// The source of a position is the account whose fill opened it: a sub-account of
/// the task's wallet when the fill came from one, the wallet itself otherwise.
///
/// Whether a close filled is the caller's business; a close that failed does not
/// stop the others.
pub async fn close_orphans<F, Fut>(
    book: &PerpsBook,
    state: &SharedState,
    now_ms: i64,
    mid: impl Fn(&str) -> Option<f64>,
    close: F,
) -> Result<usize, String>
where
    F: Fn(PerpsPosition, f64) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let positions = book
        .open_positions(None)
        .await
        .map_err(|error| format!("the open positions could not be read: {error}"))?;
    let mut handed = 0;
    for position in positions {
        if position.status != PositionStatus::Open {
            continue;
        }
        let Some(task) = book
            .get_task(position.task_id)
            .await
            .map_err(|error| format!("the task of a position could not be read: {error}"))?
        else {
            continue;
        };
        if !task.enabled {
            continue;
        }
        // The fill that opened the position may have come from a sub-account of the
        // task's wallet; the position is compared with the account that traded.
        let source = match book
            .signal_address(position.task_id, position.source_tid)
            .await
        {
            Ok(Some(address)) => address,
            Ok(None) => task.address.clone(),
            // Without a reliable answer the position is left alone.
            Err(_) => continue,
        };
        let Some(fetched_at) = state.source_fetched_at(&source) else {
            continue;
        };
        if fetched_at <= position.opened_at_ms || now_ms - fetched_at > STATE_MAX_AGE_MS {
            continue;
        }
        let source_side = state
            .source_position(&source, &position.coin)
            .and_then(|source| PositionSide::from_signed(source.szi));
        if source_side == Some(position.side) {
            continue;
        }
        let Some(price) = mid(&position.coin).filter(|price| price.is_finite() && *price > 0.0)
        else {
            continue;
        };
        // The outcome is the caller's business; a failed close is tried again at
        // the next round.
        let _ = close(position, price).await;
        handed += 1;
    }
    Ok(handed)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use crate::perps::book::{NewSignal, NewTask};
    use crate::perps::info::ExchangePosition;
    use crate::perps::types::{PerpsTask, PositionSide, PositionStatus, SignalKind};
    use crate::trader::paper::TradingMode;

    use super::*;

    const NOW: i64 = 1_700_000_000_000;
    const SOURCE: &str = "0x1111111111111111111111111111111111111111";
    const MID: f64 = 60_000.0;

    struct World {
        _directory: tempfile::TempDir,
        book: PerpsBook,
        task: PerpsTask,
    }

    async fn world() -> World {
        let directory = tempfile::tempdir().expect("temporary directory");
        let book = PerpsBook::open(&directory.path().join("perps.db")).expect("open the book");
        let task = book
            .insert_task(NewTask {
                name: "top trader".to_string(),
                address: SOURCE.to_string(),
                coins: vec!["BTC".to_string(), "ETH".to_string(), "SOL".to_string()],
                enabled: true,
                mode: TradingMode::Paper,
                margin_per_trade_usdc: 50.0,
                max_leverage: 20,
                min_source_notional_usdc: 100.0,
                slippage_pct: 0.003,
                close_slippage_pct: 0.01,
            })
            .await
            .expect("task");
        World {
            _directory: directory,
            book,
            task,
        }
    }

    fn position(
        task_id: i64,
        coin: &str,
        side: PositionSide,
        mode: TradingMode,
    ) -> PerpsPosition {
        PerpsPosition {
            id: 0,
            task_id,
            coin: coin.to_string(),
            side,
            size: 0.00833,
            entry_px: 60_000.0,
            leverage: 10,
            margin_usdc: 50.0,
            mode,
            status: PositionStatus::Open,
            close_reason: None,
            opened_at_ms: NOW,
            closed_at_ms: None,
            source_tid: 42,
        }
    }

    async fn add(book: &PerpsBook, position: PerpsPosition) -> PerpsPosition {
        book.insert_position(position).await.expect("position")
    }

    fn exchange_position(coin: &str, szi: f64) -> ExchangePosition {
        ExchangePosition {
            coin: coin.to_string(),
            szi,
            entry_px: 60_000.0,
            cross: false,
            leverage: 10,
            liquidation_px: None,
            margin_used: 50.0,
            position_value: szi.abs() * 60_000.0,
            unrealized_pnl: 0.0,
        }
    }

    fn account(positions: Vec<ExchangePosition>, fetched_at_ms: i64) -> AccountState {
        AccountState {
            positions,
            account_value: 5_000.0,
            total_margin_used: 50.0,
            withdrawable: 4_950.0,
            fetched_at_ms,
            spot_collateral: false,
        }
    }

    fn mid(coin: &str) -> Option<f64> {
        (coin == "BTC" || coin == "ETH").then_some(MID)
    }

    // ---- reconcile_positions -------------------------------------------------

    #[tokio::test]
    async fn a_position_that_no_longer_exists_on_the_exchange_is_closed_as_external() {
        let world = world().await;
        let stored = add(
            &world.book,
            position(world.task.id, "BTC", PositionSide::Long, TradingMode::Live),
        )
        .await;

        let messages = reconcile_positions(
            &world.book,
            &account(vec![exchange_position("ETH", 10.0)], NOW + 5_000),
            NOW + 6_000,
        )
        .await
        .expect("reconcile");

        assert_eq!(
            world
                .book
                .position_for_coin("BTC", TradingMode::Live)
                .await
                .unwrap(),
            None
        );
        let all = world
            .book
            .positions(Some(TradingMode::Live), 10)
            .await
            .unwrap();
        assert_eq!(all.len(), 1);
        let closed = &all[0];
        assert_eq!(closed.id, stored.id);
        assert_eq!(closed.status, PositionStatus::Closed);
        assert_eq!(closed.close_reason.as_deref(), Some("external"));
        assert_eq!(closed.size, 0.0);
        assert_eq!(closed.margin_usdc, 0.0);
        assert_eq!(closed.closed_at_ms, Some(NOW + 6_000));
        assert!(
            world.book.fills(10).await.unwrap().is_empty(),
            "the price of a close made outside Screeny is not known, so no fill is recorded"
        );
        assert_eq!(messages.len(), 1);
        assert!(messages[0].contains("BTC"), "{}", messages[0]);
        assert!(messages[0].contains("external"), "{}", messages[0]);
        assert!(!messages[0].contains(SOURCE), "{}", messages[0]);
    }

    #[tokio::test]
    async fn a_position_the_exchange_reports_with_zero_size_is_closed_as_external() {
        let world = world().await;
        add(
            &world.book,
            position(world.task.id, "BTC", PositionSide::Long, TradingMode::Live),
        )
        .await;

        let messages = reconcile_positions(
            &world.book,
            &account(vec![exchange_position("BTC", 0.0)], NOW + 5_000),
            NOW + 6_000,
        )
        .await
        .expect("reconcile");

        assert_eq!(messages.len(), 1);
        assert_eq!(
            world
                .book
                .position_for_coin("BTC", TradingMode::Live)
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn a_position_whose_size_differs_follows_the_exchange() {
        let world = world().await;
        let stored = add(
            &world.book,
            position(world.task.id, "BTC", PositionSide::Long, TradingMode::Live),
        )
        .await;

        let messages = reconcile_positions(
            &world.book,
            &account(vec![exchange_position("BTC", 0.005)], NOW + 5_000),
            NOW + 6_000,
        )
        .await
        .expect("reconcile");

        let followed = world
            .book
            .position_for_coin("BTC", TradingMode::Live)
            .await
            .unwrap()
            .expect("still open");
        assert_eq!(followed.id, stored.id);
        assert_eq!(followed.size, 0.005);
        assert_eq!(followed.status, PositionStatus::Open);
        assert_eq!(followed.close_reason, None);
        assert_eq!(followed.closed_at_ms, None);
        assert_eq!(followed.entry_px, 60_000.0);
        assert!(
            (followed.margin_usdc - 50.0 * 0.005 / 0.00833).abs() < 1e-9,
            "{}",
            followed.margin_usdc
        );
        assert_eq!(messages.len(), 1);
        assert!(messages[0].contains("BTC"), "{}", messages[0]);
    }

    #[tokio::test]
    async fn a_position_on_the_exchange_that_is_not_in_the_book_is_never_touched() {
        let world = world().await;
        let stored = add(
            &world.book,
            position(world.task.id, "BTC", PositionSide::Long, TradingMode::Live),
        )
        .await;

        let messages = reconcile_positions(
            &world.book,
            &account(
                vec![exchange_position("BTC", 0.00833), exchange_position("DOGE", 1_000.0)],
                NOW + 5_000,
            ),
            NOW + 6_000,
        )
        .await
        .expect("reconcile");

        assert!(messages.is_empty(), "{messages:?}");
        assert_eq!(
            world
                .book
                .position_for_coin("BTC", TradingMode::Live)
                .await
                .unwrap(),
            Some(stored)
        );
        assert_eq!(
            world
                .book
                .position_for_coin("DOGE", TradingMode::Live)
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn a_paper_position_is_not_compared_with_the_exchange() {
        let world = world().await;
        let stored = add(
            &world.book,
            position(world.task.id, "BTC", PositionSide::Long, TradingMode::Paper),
        )
        .await;

        let messages = reconcile_positions(&world.book, &account(vec![], NOW + 5_000), NOW + 6_000)
            .await
            .expect("reconcile");

        assert!(messages.is_empty(), "{messages:?}");
        assert_eq!(
            world
                .book
                .position_for_coin("BTC", TradingMode::Paper)
                .await
                .unwrap(),
            Some(stored)
        );
    }

    #[tokio::test]
    async fn an_account_state_from_before_the_position_was_opened_is_not_compared() {
        let world = world().await;
        let stored = add(
            &world.book,
            position(world.task.id, "BTC", PositionSide::Long, TradingMode::Live),
        )
        .await;

        let messages = reconcile_positions(&world.book, &account(vec![], NOW - 1), NOW + 6_000)
            .await
            .expect("reconcile");
        assert!(messages.is_empty(), "{messages:?}");
        assert_eq!(
            world
                .book
                .position_for_coin("BTC", TradingMode::Live)
                .await
                .unwrap(),
            Some(stored.clone())
        );

        // A state fetched at the moment the position was booked already knows it.
        let messages = reconcile_positions(&world.book, &account(vec![], NOW), NOW + 6_000)
            .await
            .expect("reconcile");
        assert_eq!(messages.len(), 1);
        assert_eq!(
            world
                .book
                .position_for_coin("BTC", TradingMode::Live)
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn a_position_the_exchange_reports_in_the_opposite_direction_is_closed_as_external() {
        let world = world().await;
        let stored = add(
            &world.book,
            position(world.task.id, "BTC", PositionSide::Long, TradingMode::Live),
        )
        .await;

        let messages = reconcile_positions(
            &world.book,
            &account(vec![exchange_position("BTC", -0.00833)], NOW + 5_000),
            NOW + 6_000,
        )
        .await
        .expect("reconcile");

        assert_eq!(
            world
                .book
                .position_for_coin("BTC", TradingMode::Live)
                .await
                .unwrap(),
            None,
            "the book's long is gone; the short on the exchange was not opened by Screeny"
        );
        let all = world
            .book
            .positions(Some(TradingMode::Live), 10)
            .await
            .unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, stored.id);
        assert_eq!(all[0].status, PositionStatus::Closed);
        assert_eq!(all[0].close_reason.as_deref(), Some("external"));
        assert_eq!(messages.len(), 1);
        assert!(messages[0].contains("BTC"), "{}", messages[0]);
    }

    #[tokio::test]
    async fn a_pending_close_is_only_checked_for_existence() {
        let world = world().await;
        let mut pending = position(
            world.task.id,
            "BTC",
            PositionSide::Long,
            TradingMode::Live,
        );
        pending.status = PositionStatus::Closing;
        pending.size = 0.004;
        pending.margin_usdc = 24.0;
        let stored = add(&world.book, pending).await;

        // The exchange still shows the whole size: a close is pending, and its
        // retries deal with the difference.
        let messages = reconcile_positions(
            &world.book,
            &account(vec![exchange_position("BTC", 0.00833)], NOW + 5_000),
            NOW + 6_000,
        )
        .await
        .expect("reconcile");
        assert!(messages.is_empty(), "{messages:?}");
        assert_eq!(
            world
                .book
                .position_for_coin("BTC", TradingMode::Live)
                .await
                .unwrap(),
            Some(stored)
        );

        let messages = reconcile_positions(&world.book, &account(vec![], NOW + 7_000), NOW + 8_000)
            .await
            .expect("reconcile");
        assert_eq!(messages.len(), 1);
        let all = world
            .book
            .positions(Some(TradingMode::Live), 10)
            .await
            .unwrap();
        assert_eq!(all[0].status, PositionStatus::Closed);
        assert_eq!(all[0].close_reason.as_deref(), Some("external"));
    }

    #[tokio::test]
    async fn every_position_is_compared_on_its_own() {
        let world = world().await;
        let gone = add(
            &world.book,
            position(world.task.id, "BTC", PositionSide::Long, TradingMode::Live),
        )
        .await;
        let smaller = add(
            &world.book,
            position(world.task.id, "ETH", PositionSide::Short, TradingMode::Live),
        )
        .await;
        let same = add(
            &world.book,
            position(world.task.id, "SOL", PositionSide::Long, TradingMode::Live),
        )
        .await;

        let messages = reconcile_positions(
            &world.book,
            &account(
                vec![
                    exchange_position("ETH", -0.005),
                    exchange_position("SOL", 0.00833),
                    exchange_position("DOGE", 1_000.0),
                ],
                NOW + 5_000,
            ),
            NOW + 6_000,
        )
        .await
        .expect("reconcile");

        assert_eq!(messages.len(), 2, "{messages:?}");
        let open = world
            .book
            .open_positions(Some(TradingMode::Live))
            .await
            .unwrap();
        assert_eq!(open.len(), 2);
        assert_eq!(open[0].id, smaller.id);
        assert_eq!(open[0].size, 0.005);
        assert_eq!(open[1], same);
        let all = world
            .book
            .positions(Some(TradingMode::Live), 10)
            .await
            .unwrap();
        assert_eq!(all.iter().filter(|p| p.id == gone.id).count(), 1);
        assert_eq!(
            all.iter().find(|p| p.id == gone.id).unwrap().status,
            PositionStatus::Closed
        );
    }

    // ---- close_orphans -------------------------------------------------------

    /// The state of the source at `fetched_at_ms`.
    fn source(positions: Vec<ExchangePosition>, fetched_at_ms: i64) -> SharedState {
        let state = SharedState::new();
        state.set_source(SOURCE, account(positions, fetched_at_ms));
        state
    }

    #[tokio::test]
    async fn a_position_whose_source_no_longer_holds_the_market_is_handed_to_the_close() {
        let world = world().await;
        let stored = add(
            &world.book,
            position(world.task.id, "BTC", PositionSide::Long, TradingMode::Paper),
        )
        .await;
        let state = source(vec![exchange_position("ETH", 10.0)], NOW + 1_000);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorder = calls.clone();
        let close = move |position: PerpsPosition, price: f64| {
            recorder
                .lock()
                .unwrap()
                .push((position.id, position.coin.clone(), price));
            async { Ok::<(), String>(()) }
        };

        let handed = close_orphans(&world.book, &state, NOW + 2_000, mid, close)
            .await
            .expect("orphans");

        assert_eq!(handed, 1);
        assert_eq!(
            *calls.lock().unwrap(),
            vec![(stored.id, "BTC".to_string(), MID)]
        );
    }

    #[tokio::test]
    async fn a_source_position_with_zero_size_counts_as_flat() {
        let world = world().await;
        add(
            &world.book,
            position(world.task.id, "BTC", PositionSide::Long, TradingMode::Paper),
        )
        .await;
        let state = source(vec![exchange_position("BTC", 0.0)], NOW + 1_000);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorder = calls.clone();
        let close = move |position: PerpsPosition, _price: f64| {
            recorder.lock().unwrap().push(position.id);
            async { Ok::<(), String>(()) }
        };

        let handed = close_orphans(&world.book, &state, NOW + 2_000, mid, close)
            .await
            .expect("orphans");

        assert_eq!(handed, 1);
        assert_eq!(calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_position_whose_source_holds_the_market_stays() {
        let world = world().await;
        add(
            &world.book,
            position(world.task.id, "BTC", PositionSide::Long, TradingMode::Paper),
        )
        .await;
        add(
            &world.book,
            position(world.task.id, "ETH", PositionSide::Short, TradingMode::Live),
        )
        .await;
        let state = source(
            vec![exchange_position("BTC", 0.5), exchange_position("ETH", -5.0)],
            NOW + 1_000,
        );
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorder = calls.clone();
        let close = move |position: PerpsPosition, _price: f64| {
            recorder.lock().unwrap().push(position.id);
            async { Ok::<(), String>(()) }
        };

        let handed = close_orphans(&world.book, &state, NOW + 2_000, mid, close)
            .await
            .expect("orphans");

        assert_eq!(handed, 0);
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_position_whose_source_holds_the_opposite_direction_is_handed_to_the_close() {
        let world = world().await;
        add(
            &world.book,
            position(world.task.id, "BTC", PositionSide::Long, TradingMode::Paper),
        )
        .await;
        let state = source(vec![exchange_position("BTC", -0.5)], NOW + 1_000);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorder = calls.clone();
        let close = move |position: PerpsPosition, _price: f64| {
            recorder.lock().unwrap().push(position.id);
            async { Ok::<(), String>(()) }
        };

        let handed = close_orphans(&world.book, &state, NOW + 2_000, mid, close)
            .await
            .expect("orphans");

        assert_eq!(handed, 1);
        assert_eq!(calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn without_a_source_state_nothing_is_closed() {
        let world = world().await;
        add(
            &world.book,
            position(world.task.id, "BTC", PositionSide::Long, TradingMode::Paper),
        )
        .await;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorder = calls.clone();
        let close = move |position: PerpsPosition, _price: f64| {
            recorder.lock().unwrap().push(position.id);
            async { Ok::<(), String>(()) }
        };

        let handed = close_orphans(&world.book, &SharedState::new(), NOW + 2_000, mid, close)
            .await
            .expect("orphans");

        assert_eq!(handed, 0);
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_source_state_that_is_too_old_or_older_than_the_position_closes_nothing() {
        let world = world().await;
        add(
            &world.book,
            position(world.task.id, "BTC", PositionSide::Long, TradingMode::Paper),
        )
        .await;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorder = calls.clone();
        let close = move |position: PerpsPosition, _price: f64| {
            recorder.lock().unwrap().push(position.id);
            async { Ok::<(), String>(()) }
        };

        let now = NOW + 100_000;
        // Fetched 30 seconds ago: still fresh enough.
        let handed = close_orphans(
            &world.book,
            &source(vec![], now - 30_000),
            now,
            mid,
            close.clone(),
        )
        .await
        .expect("orphans");
        assert_eq!(handed, 1);

        let handed = close_orphans(
            &world.book,
            &source(vec![], now - 30_001),
            now,
            mid,
            close.clone(),
        )
        .await
        .expect("orphans");
        assert_eq!(handed, 0);

        // Fresh, but fetched before the position was booked: it cannot know it.
        let handed = close_orphans(
            &world.book,
            &source(vec![], NOW),
            NOW + 1_000,
            mid,
            close,
        )
        .await
        .expect("orphans");
        assert_eq!(handed, 0);
        assert_eq!(calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_paused_or_deleted_task_is_left_alone() {
        let world = world().await;
        add(
            &world.book,
            position(world.task.id, "BTC", PositionSide::Long, TradingMode::Paper),
        )
        .await;
        let state = source(vec![], NOW + 1_000);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorder = calls.clone();
        let close = move |position: PerpsPosition, _price: f64| {
            recorder.lock().unwrap().push(position.id);
            async { Ok::<(), String>(()) }
        };

        let mut paused = world.task.clone();
        paused.enabled = false;
        assert!(world.book.update_task(paused).await.unwrap());
        let handed = close_orphans(&world.book, &state, NOW + 2_000, mid, close.clone())
            .await
            .expect("orphans");
        assert_eq!(handed, 0);

        assert!(world.book.delete_task(world.task.id).await.unwrap());
        let handed = close_orphans(&world.book, &state, NOW + 2_000, mid, close)
            .await
            .expect("orphans");
        assert_eq!(handed, 0);
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn without_a_usable_price_nothing_is_closed() {
        let world = world().await;
        add(
            &world.book,
            position(world.task.id, "BTC", PositionSide::Long, TradingMode::Paper),
        )
        .await;
        let state = source(vec![], NOW + 1_000);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorder = calls.clone();
        let close = move |position: PerpsPosition, _price: f64| {
            recorder.lock().unwrap().push(position.id);
            async { Ok::<(), String>(()) }
        };

        for price in [None, Some(0.0), Some(-1.0), Some(f64::NAN)] {
            let handed = close_orphans(
                &world.book,
                &state,
                NOW + 2_000,
                |_coin| price,
                close.clone(),
            )
            .await
            .expect("orphans");
            assert_eq!(handed, 0, "{price:?}");
        }
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_pending_close_is_not_an_orphan() {
        let world = world().await;
        let mut pending = position(
            world.task.id,
            "BTC",
            PositionSide::Long,
            TradingMode::Live,
        );
        pending.status = PositionStatus::Closing;
        add(&world.book, pending).await;
        let state = source(vec![], NOW + 1_000);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorder = calls.clone();
        let close = move |position: PerpsPosition, _price: f64| {
            recorder.lock().unwrap().push(position.id);
            async { Ok::<(), String>(()) }
        };

        let handed = close_orphans(&world.book, &state, NOW + 2_000, mid, close)
            .await
            .expect("orphans");

        assert_eq!(handed, 0);
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_failing_close_does_not_stop_the_others() {
        let world = world().await;
        let first = add(
            &world.book,
            position(world.task.id, "BTC", PositionSide::Long, TradingMode::Paper),
        )
        .await;
        let second = add(
            &world.book,
            position(world.task.id, "ETH", PositionSide::Short, TradingMode::Live),
        )
        .await;
        let state = source(vec![], NOW + 1_000);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorder = calls.clone();
        let close = move |position: PerpsPosition, _price: f64| {
            recorder.lock().unwrap().push(position.id);
            async move {
                if position.id == first.id {
                    Err("the exchange could not be reached".to_string())
                } else {
                    Ok(())
                }
            }
        };

        let handed = close_orphans(&world.book, &state, NOW + 2_000, mid, close)
            .await
            .expect("orphans");

        assert_eq!(handed, 2);
        assert_eq!(*calls.lock().unwrap(), vec![first.id, second.id]);
        // The book is not changed by handing a position over.
        assert_eq!(world.book.open_positions(None).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_position_mirrored_from_a_sub_account_is_compared_with_that_sub_account() {
        const SUB_ACCOUNT: &str = "0x2222222222222222222222222222222222222222";
        let world = world().await;
        let stored = add(
            &world.book,
            position(world.task.id, "BTC", PositionSide::Long, TradingMode::Paper),
        )
        .await;
        // The fill that opened the position came from a sub-account of the task's
        // wallet, not from the wallet itself.
        world
            .book
            .claim_signal(NewSignal {
                task_id: world.task.id,
                address: SUB_ACCOUNT.to_string(),
                tid: 42,
                coin: "BTC".to_string(),
                kind: SignalKind::Open,
                px: 60_000.0,
                sz: 0.5,
                time_ms: NOW,
            })
            .await
            .expect("claim");

        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorder = calls.clone();
        let close = move |position: PerpsPosition, _price: f64| {
            recorder.lock().unwrap().push(position.id);
            async { Ok::<(), String>(()) }
        };

        // The sub-account still holds the market; the wallet itself never did.
        let state = SharedState::new();
        state.set_source(SOURCE, account(vec![], NOW + 1_000));
        state.set_source(
            SUB_ACCOUNT,
            account(vec![exchange_position("BTC", 0.5)], NOW + 1_000),
        );
        let handed = close_orphans(&world.book, &state, NOW + 2_000, mid, close)
            .await
            .expect("orphans");
        assert_eq!(handed, 0);
        assert!(calls.lock().unwrap().is_empty());

        // The sub-account is flat, although the wallet itself holds the market.
        let recorder = calls.clone();
        let close = move |position: PerpsPosition, _price: f64| {
            recorder.lock().unwrap().push(position.id);
            async { Ok::<(), String>(()) }
        };
        let state = SharedState::new();
        state.set_source(
            SOURCE,
            account(vec![exchange_position("BTC", 0.5)], NOW + 1_000),
        );
        state.set_source(SUB_ACCOUNT, account(vec![], NOW + 1_000));
        let handed = close_orphans(&world.book, &state, NOW + 2_000, mid, close)
            .await
            .expect("orphans");
        assert_eq!(handed, 1);
        assert_eq!(*calls.lock().unwrap(), vec![stored.id]);
    }
}
