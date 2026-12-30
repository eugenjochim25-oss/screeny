// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Copy buys the fast path already sent: the place they hold in the book from before the
//! send, and the round they are booked as once the chain confirms them.

use crate::common;

use screenerbot::positions::operations::{
    book_landed_copy_buy, reserve_copy_buy, LandedCopyBuy, NotBooked, ReserveRefusal,
};
use screenerbot::positions::{db, state, PositionManagement, PositionOrigin};

/// The task whose buy is copied.
const TASK_ID: i64 = 12;
/// The wallet the copied buy was seen on.
const SOURCE: &str = "TargetWallet1111111111111111111111111111111";
/// The mint the copy bought. A real 32-byte key, so the chain's address check accepts it
/// the way it accepts every mint the fast path reports; nothing on chain uses it.
const MINT: &str = "11111111111111111111111111111112";
/// A second mint, for a copy that competes for a slot.
const OTHER_MINT: &str = "11111111111111111111111111111113";
/// What the copy spent on its buy.
const SPENT_LAMPORTS: u64 = 31_900_000;
/// What the chain reports the copy received: 1,000 tokens at six decimals.
const RECEIVED: u64 = 1_000_000_000;

/// An isolated store with the positions database, `slots` trading slots and a token
/// database of its own. No chain runtime is installed: nothing here may reach a node.
async fn book(slots: usize) -> tempfile::TempDir {
    let directory = common::isolated_env();
    screenerbot::paths::ensure_all_directories().expect("create data directories");
    common::configure_own_wallet();
    common::seed_decimals(MINT, 6);
    common::seed_decimals(OTHER_MINT, 6);
    let path = screenerbot::chains::get_tokens_db_path();
    let tokens = std::sync::Arc::new(
        screenerbot::tokens::TokenDatabase::new(
            &path.to_string_lossy(),
            screenerbot::chains::ChainId::Solana,
        )
        .expect("open the token store"),
    );
    screenerbot::tokens::install_database(tokens);
    screenerbot::positions::initialize_positions_database()
        .await
        .expect("open the positions store");
    state::init_global_position_semaphore(slots);
    directory
}

/// An open round of [`MINT`] the book already holds, stored and in memory.
async fn open_round() -> i64 {
    let mut position = common::test_position(1.0, 1.0);
    position.mint = MINT.to_owned();
    position.id = None;
    let id = db::save_position(&position)
        .await
        .expect("persist the open round");
    position.id = Some(id);
    state::add_position(position).await;
    id
}

/// A copy buy of `mint` the chain confirmed under `signature`.
fn landed(mint: &str, signature: &str) -> LandedCopyBuy {
    LandedCopyBuy {
        task_id: TASK_ID,
        source_wallet: SOURCE.to_owned(),
        mint: mint.to_owned(),
        signature: signature.to_owned(),
        spent_lamports: SPENT_LAMPORTS,
        received: RECEIVED,
    }
}

#[test]
fn a_landed_copy_buy_is_booked_as_a_copy_round_the_exit_rules_own() {
    common::run_isolated(
        module_path!(),
        "a_landed_copy_buy_is_booked_as_a_copy_round_the_exit_rules_own",
        || async {
            let _directory = book(1).await;
            let reservation = reserve_copy_buy(MINT)
                .await
                .expect("the book has room for the buy");

            let id = book_landed_copy_buy(landed(MINT, "copy-buy-signature"), reservation)
                .await
                .expect("the landed buy is booked");

            let stored = db::get_position_by_id(id)
                .await
                .expect("read the row")
                .expect("the row exists");
            assert_eq!(stored.mint, MINT);
            assert_eq!(
                stored.origin,
                PositionOrigin::Copy {
                    task_id: TASK_ID,
                    source_wallet: SOURCE.to_owned(),
                }
            );
            assert_eq!(stored.management, PositionManagement::AutoTrader);
            assert!(
                stored.management.allows_policy_exits(),
                "the exit rules own the round"
            );
            assert!(
                !stored.management.allows_copy_sell(),
                "a target's sell is not mirrored"
            );
            assert_eq!(
                stored.entry_transaction_signature.as_deref(),
                Some("copy-buy-signature")
            );
            let spent = SPENT_LAMPORTS as f64 / 1_000_000_000.0;
            assert_eq!(stored.entry_size_native, spent);
            assert_eq!(stored.total_size_native, spent);
            assert!(
                (stored.entry_price - spent / 1_000.0).abs() < 1e-12,
                "priced from what was spent and what was received: {}",
                stored.entry_price
            );
            assert!(
                !stored.transaction_entry_verified,
                "the chain verifies the entry, not this booking"
            );
            assert_eq!(stored.token_amount, None);

            let round = state::get_open_round_by_mint(MINT)
                .await
                .expect("the round is in memory");
            assert_eq!(round.id, Some(id));
            assert_eq!(
                state::get_mint_by_signature("copy-buy-signature")
                    .await
                    .as_deref(),
                Some(MINT)
            );
            assert!(
                !state::mints_with_pending_swaps().await.contains(MINT),
                "the settled buy no longer marks the mint as in flight"
            );
            let (_, queued) = screenerbot::positions::queue::get_queue_status().await;
            assert!(
                queued
                    .iter()
                    .any(|signature| signature == "copy-buy-signature"),
                "the entry is handed to verification"
            );

            // The booked round keeps the trading slot it took.
            assert_eq!(
                reserve_copy_buy(OTHER_MINT).await.err(),
                Some(ReserveRefusal::NoSlot)
            );
            assert!(
                state::release_position_slot(id).await,
                "the round is registered as the slot's holder"
            );
        },
    );
}

#[test]
fn a_copy_buy_is_not_reserved_for_a_mint_the_book_holds() {
    common::run_isolated(
        module_path!(),
        "a_copy_buy_is_not_reserved_for_a_mint_the_book_holds",
        || async {
            let _directory = book(2).await;
            let held = open_round().await;
            assert_eq!(
                state::get_open_round_by_mint(MINT)
                    .await
                    .and_then(|position| position.id),
                Some(held)
            );

            assert_eq!(
                reserve_copy_buy(MINT).await.err(),
                Some(ReserveRefusal::OpenRound)
            );
            assert!(
                !state::mints_with_pending_swaps().await.contains(MINT),
                "a refused buy leaves no mark"
            );
        },
    );
}

#[test]
fn a_copy_buy_is_not_reserved_when_every_slot_is_taken() {
    common::run_isolated(
        module_path!(),
        "a_copy_buy_is_not_reserved_when_every_slot_is_taken",
        || async {
            let _directory = book(1).await;
            let held = reserve_copy_buy(MINT).await.expect("the one slot is free");

            assert_eq!(
                reserve_copy_buy(OTHER_MINT).await.err(),
                Some(ReserveRefusal::NoSlot)
            );

            drop(held);
            assert!(
                reserve_copy_buy(OTHER_MINT).await.is_ok(),
                "a buy that gave its place back frees the slot"
            );
        },
    );
}

#[test]
fn a_reserved_copy_buy_holds_its_place_until_it_is_settled() {
    common::run_isolated(
        module_path!(),
        "a_reserved_copy_buy_holds_its_place_until_it_is_settled",
        || async {
            let _directory = book(2).await;
            let reservation = reserve_copy_buy(MINT)
                .await
                .expect("the book has room for the buy");

            assert!(
                state::holds_open_round(MINT).await,
                "no second open of the mint starts while the buy is in flight"
            );
            assert!(
                state::mints_with_pending_swaps().await.contains(MINT),
                "the wallet-history sync leaves the mint to the trader"
            );

            drop(reservation);
            assert!(!state::holds_open_round(MINT).await);
            assert!(!state::mints_with_pending_swaps().await.contains(MINT));
        },
    );
}

#[test]
fn a_landed_buy_of_a_mint_that_gained_an_open_round_is_not_booked() {
    common::run_isolated(
        module_path!(),
        "a_landed_buy_of_a_mint_that_gained_an_open_round_is_not_booked",
        || async {
            let _directory = book(2).await;
            let reservation = reserve_copy_buy(MINT)
                .await
                .expect("the book has room for the buy");
            // The mint gains an open round while the copy is in flight.
            let other = open_round().await;

            let refusal = book_landed_copy_buy(landed(MINT, "copy-buy-signature"), reservation)
                .await
                .expect_err("a second open round is refused");

            assert_eq!(refusal, NotBooked::OpenRound);
            assert_eq!(
                state::get_open_round_by_mint(MINT)
                    .await
                    .and_then(|position| position.id),
                Some(other),
                "the book holds the round it already had"
            );
            assert!(
                !state::mints_with_pending_swaps().await.contains(MINT),
                "the refused buy gives its place back"
            );
        },
    );
}

#[test]
fn a_landed_buy_without_tokens_is_not_booked() {
    common::run_isolated(
        module_path!(),
        "a_landed_buy_without_tokens_is_not_booked",
        || async {
            let _directory = book(2).await;
            let reservation = reserve_copy_buy(MINT)
                .await
                .expect("the book has room for the buy");
            let mut buy = landed(MINT, "copy-buy-signature");
            buy.received = 0;

            let refusal = book_landed_copy_buy(buy, reservation)
                .await
                .expect_err("a buy that received nothing is not a position");

            assert_eq!(refusal, NotBooked::NoTokens);
            assert!(state::get_open_round_by_mint(MINT).await.is_none());
            assert!(
                !state::holds_open_round(MINT).await,
                "the place is given back"
            );
        },
    );
}
