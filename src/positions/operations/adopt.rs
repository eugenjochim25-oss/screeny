// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Copy buys the fast path already sent.
//!
//! The fast path sends a copy buy without the positions system's open path, so nothing
//! books what it bought: the tokens arrive in the wallet and no exit rule ever sees them.
//! These two steps close that gap without slowing the send down. [`reserve_copy_buy`] is
//! called before the buy goes out and holds the mint's place in the book — one open round,
//! one swap in flight, one trading slot — until the buy is settled. [`book_landed_copy_buy`]
//! is called once the chain confirms the buy and turns the reservation into the open round
//! the exit rules own.

use super::open::effective_entry_price_native;
use crate::chains::RawAmount;
use crate::logger::{self, LogTag};
use crate::positions::db as positions_db;
use crate::positions::queue::{enqueue_verification, VerificationItem};
use crate::positions::state::{
    acquire_position_lock, add_position, add_signature_to_index, hold_pending_open,
    mark_swap_in_flight, register_position_slot, try_take_position_slot, PendingOpenGuard,
    SwapInFlight, PENDING_OPEN_TTL_SECS,
};
use crate::positions::types::{
    Book, Opening, Position, PositionManagement, PositionOrigin, VerificationKind,
};
use chrono::Utc;
use tokio::sync::SemaphorePermit;

/// Why a copy buy was given no place in the book.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReserveRefusal {
    /// The positions store is not open, so nothing could be booked later.
    Store(String),
    /// The mint already has an open round, or an open of it is in flight.
    OpenRound,
    /// Every trading slot is taken.
    NoSlot,
}

/// A copy buy's place in the book, held from before the send until the buy is settled.
///
/// Dropping it gives the place back: the pending-open mark and the in-flight mark of the
/// mint are cleared and the trading slot returns to the pool. That is what a send that
/// failed, a buy the chain never confirmed and a buy rolled back all do.
#[derive(Debug)]
pub struct CopyBuyReservation {
    pending: PendingOpenGuard,
    in_flight: SwapInFlight,
    slot: SemaphorePermit<'static>,
}

/// A copy buy the chain confirmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandedCopyBuy {
    /// The task whose target bought the token.
    pub task_id: i64,
    /// The target wallet the buy was copied from.
    pub source_wallet: String,
    pub mint: String,
    /// The copy's own buy transaction.
    pub signature: String,
    /// What the copy spent, in lamports.
    pub spent_lamports: u64,
    /// What the chain reports the copy received, in the token's base units.
    pub received: u64,
}

/// Why a landed copy buy was not booked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotBooked {
    /// The chain reports no tokens received: there is nothing to exit.
    NoTokens,
    /// The positions store is not open, or its open round could not be read.
    Store(String),
    /// The mint gained an open round while the buy was in flight.
    OpenRound,
    /// The token could not be resolved.
    Token(String),
    /// No entry price follows from what was spent and received.
    Price,
    /// The row could not be stored; the wallet-history sync books the tokens instead.
    Unsaved,
}

/// Reserve the place a copy buy of `mint` takes in the book.
///
/// Refuses a mint the book already holds, and refuses when no trading slot is free: a buy
/// that cannot be booked must not be sent. Nothing here waits — the fast path's send is
/// not held up by a lock or a queue.
pub async fn reserve_copy_buy(mint: &str) -> Result<CopyBuyReservation, ReserveRefusal> {
    let store_chain = positions_db::get_store_chain()
        .await
        .map_err(|error| ReserveRefusal::Store(error.to_string()))?;
    if crate::positions::state::holds_open_round(mint).await {
        return Err(ReserveRefusal::OpenRound);
    }
    let slot = try_take_position_slot().ok_or(ReserveRefusal::NoSlot)?;
    Ok(CopyBuyReservation {
        pending: hold_pending_open(mint, PENDING_OPEN_TTL_SECS),
        in_flight: mark_swap_in_flight(store_chain, mint),
        slot,
    })
}

/// Book a landed copy buy as the open round of its mint, owned by the exit rules.
///
/// The round is a copy position under the task, managed by the auto-trader: take-profit
/// and stop-loss decide when it leaves, and a target's sell is not mirrored. Its entry is
/// priced from what the copy spent and what the chain says it received, and is handed to
/// verification like any other entry. A buy that cannot be booked is reported; the
/// reservation is given back either way.
pub async fn book_landed_copy_buy(
    buy: LandedCopyBuy,
    reservation: CopyBuyReservation,
) -> Result<i64, NotBooked> {
    let CopyBuyReservation {
        pending,
        in_flight,
        slot,
    } = reservation;
    if buy.received == 0 {
        return Err(NotBooked::NoTokens);
    }
    let store_chain = positions_db::get_store_chain()
        .await
        .map_err(|error| NotBooked::Store(error.to_string()))?;
    // The store's chain converts its own base units; the round holds no chain constant.
    let size_native = crate::chains::adapter_for(store_chain).raw_to_native(buy.spent_lamports);

    // A mint has one open round. The reservation's own pending mark is not an open round,
    // so the guard here is the round memory and storage hold.
    let _lock = acquire_position_lock(&buy.mint).await;
    let in_memory = crate::positions::state::get_open_round_by_mint(&buy.mint)
        .await
        .and_then(|position| position.id);
    let open_round = match in_memory {
        Some(id) => Some(id),
        None => positions_db::get_open_round_id(&buy.mint)
            .await
            .map_err(|error| NotBooked::Store(error.to_string()))?,
    };
    if open_round.is_some() {
        return Err(NotBooked::OpenRound);
    }

    let resolved = crate::tokens::ensure_copy_token_available(store_chain, &buy.mint, None)
        .await
        .map_err(|error| NotBooked::Token(error.to_string()))?;
    let received = RawAmount::from(buy.received);
    let entry_price = effective_entry_price_native(size_native, received, resolved.token.decimals)
        .ok_or(NotBooked::Price)?;
    if resolved.minimal {
        crate::tokens::copy_bootstrap::spawn_after_copy_buy(store_chain, &buy.mint);
    }

    let mut position = Position::opening(Opening {
        mint: buy.mint.clone(),
        symbol: resolved.token.symbol.clone(),
        name: resolved.token.name.clone(),
        entry_price,
        entry_time: Utc::now(),
        size_native,
        entry_signature: Some(buy.signature.clone()),
        origin: PositionOrigin::Copy {
            task_id: buy.task_id,
            source_wallet: buy.source_wallet.clone(),
        },
        management: PositionManagement::AutoTrader,
        entry_liquidity: None,
        book: Book::Live,
    });
    let position_id = match super::persist_position_with_retry(&position).await {
        super::Persisted::Opened(position_id) => position_id,
        super::Persisted::Added(_) => return Err(NotBooked::OpenRound),
        super::Persisted::Unsaved => return Err(NotBooked::Unsaved),
    };
    position.id = Some(position_id);

    add_position(position).await;
    drop(in_flight);

    // The slot stays taken for the life of the round, and the round is registered as its
    // holder so that the first terminal path to run frees it exactly once.
    slot.forget();
    register_position_slot(position_id).await;
    add_signature_to_index(&buy.signature, &buy.mint).await;
    crate::events::record_position_event(
        &position_id.to_string(),
        &buy.mint,
        "opened",
        Some(&buy.signature),
        None,
        size_native,
        received,
        None,
        None,
    )
    .await;

    // An open position's token takes the OpenPosition priority, the fastest update cadence.
    if let Some(db) = crate::tokens::database::database(store_chain) {
        let _ = db.update_priority(
            &buy.mint,
            crate::tokens::priorities::Priority::OpenPosition.to_value(),
        );
    }

    let expiry_height = crate::positions::settle::submission_expiry_bound().await;
    enqueue_verification(VerificationItem::new(
        buy.signature.clone(),
        buy.mint.clone(),
        Some(position_id),
        VerificationKind::Entry,
        expiry_height,
    ))
    .await;
    drop(pending);

    logger::info(
        LogTag::Positions,
        &format!(
            "Copy buy {} booked as position {} ({})",
            buy.signature, position_id, buy.mint
        ),
    );
    Ok(position_id)
}
