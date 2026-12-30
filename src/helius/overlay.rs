// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! The recent-buy overlay: what the fast exit path may sell right after a copy
//! landed.
//!
//! The SQLite position book (`positions/ledger/sync.rs`) is the only record of a
//! landed position, and it learns of a copy-buy the way it learns of any own
//! transaction: from the wallet's history, seconds later. A rollback or a fast
//! target sell that arrives inside that window finds no position there.
//!
//! This overlay bridges exactly that window. It holds, per task and mint, the
//! token amount our own copy-buy really received, read from the transaction's
//! token balances. An entry lives for [`RECENT_TTL`] and then expires; it writes
//! nothing to SQLite, so the book never sees a second row for one position.

use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use dashmap::DashMap;

use crate::chains::solana::solana_sdk::pubkey::Pubkey;

use super::decoder::DexKind;
use super::stream::TxMeta;

/// How long a landed buy is served from the overlay.
///
/// The wallet history sync that carries the position into the book runs with a
/// five second debounce and, under load, a minute later; a minute covers it with
/// room, and a sell that comes later finds the position in the book.
pub const RECENT_TTL: Duration = Duration::from_secs(60);

/// A copy-buy that landed, with the amount it really received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentBuy {
    /// The task that opened it.
    pub task_id: i64,
    /// The token received.
    pub mint: Pubkey,
    /// The pool it was bought from, when a venue built the swap.
    pub pool: Option<Pubkey>,
    /// The venue, for the exit's compute budget.
    pub dex: DexKind,
    /// The token amount received, in the mint's base units.
    pub amount: u64,
    /// The signature of our copy-buy.
    pub signature: String,
    /// When the landing was observed.
    pub landed_at: Instant,
}

impl RecentBuy {
    /// Whether the entry is past its time to live.
    pub fn is_expired(&self) -> bool {
        self.landed_at.elapsed() >= RECENT_TTL
    }
}

/// The process-wide overlay, keyed by task and mint like the engine's own
/// position ledger.
#[derive(Debug, Default)]
pub struct RecentBuys {
    buys: DashMap<(i64, Pubkey), RecentBuy>,
}

impl RecentBuys {
    /// An empty overlay.
    pub fn new() -> Self {
        Self::default()
    }

    /// The overlay every copy path of this process shares.
    pub fn shared() -> Arc<Self> {
        static SHARED: LazyLock<Arc<RecentBuys>> = LazyLock::new(|| Arc::new(RecentBuys::new()));
        Arc::clone(&SHARED)
    }

    /// Record a landed buy, replacing an older entry for the same position.
    pub fn insert(&self, buy: RecentBuy) {
        self.buys.insert((buy.task_id, buy.mint), buy);
    }

    /// The landed buy for a task and mint, while it is still fresh.
    pub fn get(&self, task_id: i64, mint: &Pubkey) -> Option<RecentBuy> {
        self.buys
            .get(&(task_id, *mint))
            .filter(|entry| !entry.is_expired())
            .map(|entry| entry.clone())
    }

    /// Forget the buy: the position was sold or given up.
    pub fn remove(&self, task_id: i64, mint: &Pubkey) -> Option<RecentBuy> {
        self.buys.remove(&(task_id, *mint)).map(|(_, buy)| buy)
    }

    /// Forget the buy only when it came from `signature`.
    ///
    /// A buy that did not land is abandoned by its signature; a newer buy of the
    /// same token for the same task, recorded in between, is left alone.
    pub fn remove_if(&self, task_id: i64, mint: &Pubkey, signature: &str) -> bool {
        self.buys
            .remove_if(&(task_id, *mint), |_, buy| buy.signature == signature)
            .is_some()
    }

    /// Whether the overlay holds a fresh buy for a task and mint.
    pub fn holds(&self, task_id: i64, mint: &Pubkey) -> bool {
        self.get(task_id, mint).is_some()
    }

    /// How many buys the overlay holds, expired ones included until the next
    /// [`RecentBuys::prune`].
    pub fn len(&self) -> usize {
        self.buys.len()
    }

    /// Whether nothing was recorded.
    pub fn is_empty(&self) -> bool {
        self.buys.is_empty()
    }

    /// Drop the expired buys.
    pub fn prune(&self) -> usize {
        let before = self.buys.len();
        self.buys.retain(|_, buy| !buy.is_expired());
        before - self.buys.len()
    }
}

/// The token amount `owner` received of `mint` in a transaction, from its
/// `preTokenBalances` and `postTokenBalances`.
///
/// It is the difference between what the owner holds after and before, summed
/// over every token account of the owner: a swap that closes one token account
/// and fills another still yields the real gain. `None` when the owner holds
/// none of the mint afterwards, or holds less than before: nothing was received,
/// and the caller must not guess an amount.
pub fn received_from_meta(meta: &TxMeta, owner: &Pubkey, mint: &Pubkey) -> Option<u64> {
    let owner = owner.to_string();
    let mint = mint.to_string();
    let held = |balances: &[super::stream::TokenBalance]| -> u128 {
        balances
            .iter()
            .filter(|balance| balance.mint == mint && balance.owner.as_deref() == Some(&owner))
            .map(|balance| u128::from(balance.amount))
            .sum()
    };
    let before = held(&meta.pre_token_balances);
    let after = held(&meta.post_token_balances);
    after
        .checked_sub(before)
        .filter(|received| *received > 0)
        .map(|received| {
            u64::try_from(received)
                .expect("a token balance difference fits the u64 amounts it comes from")
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::helius::stream::TokenBalance;

    fn balance(mint: &Pubkey, owner: Option<&Pubkey>, amount: u64) -> TokenBalance {
        TokenBalance {
            mint: mint.to_string(),
            owner: owner.map(|owner| owner.to_string()),
            amount,
        }
    }

    fn meta(pre: Vec<TokenBalance>, post: Vec<TokenBalance>) -> TxMeta {
        TxMeta {
            err: None,
            pre_token_balances: pre,
            post_token_balances: post,
        }
    }

    #[test]
    fn a_landed_buy_yields_the_amount_the_wallet_received() {
        let owner = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let other = Pubkey::new_unique();
        let meta = meta(
            vec![balance(&other, Some(&owner), 9)],
            vec![
                balance(&mint, Some(&owner), 1_250_000),
                balance(&other, Some(&owner), 9),
                // Another wallet's account of the same mint is not ours.
                balance(&mint, Some(&Pubkey::new_unique()), 500_000),
            ],
        );
        assert_eq!(received_from_meta(&meta, &owner, &mint), Some(1_250_000));
    }

    #[test]
    fn a_top_up_of_an_existing_holding_yields_only_the_gain() {
        let owner = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let meta = meta(
            vec![balance(&mint, Some(&owner), 400_000)],
            vec![
                balance(&mint, Some(&owner), 400_000),
                balance(&mint, Some(&owner), 800_000),
            ],
        );
        assert_eq!(received_from_meta(&meta, &owner, &mint), Some(800_000));
    }

    #[test]
    fn nothing_received_is_not_zero_guessable() {
        let owner = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let stranger = Pubkey::new_unique();
        assert_eq!(
            received_from_meta(
                &meta(vec![], vec![balance(&mint, Some(&stranger), 10)]),
                &owner,
                &mint
            ),
            None,
            "a buy by another wallet is not ours"
        );
        assert_eq!(
            received_from_meta(
                &meta(vec![balance(&mint, Some(&owner), 10)], vec![]),
                &owner,
                &mint
            ),
            None,
            "a sell leaves nothing to exit"
        );
        assert_eq!(
            received_from_meta(
                &meta(
                    vec![balance(&mint, Some(&owner), 10)],
                    vec![balance(&mint, None, 30)]
                ),
                &owner,
                &mint
            ),
            None,
            "an account without a reported owner cannot be attributed"
        );
    }

    #[test]
    fn a_buy_is_served_until_it_expires_and_then_the_book_answers() {
        let overlay = RecentBuys::new();
        let mint = Pubkey::new_unique();
        overlay.insert(RecentBuy {
            task_id: 4,
            mint,
            pool: Some(Pubkey::new_unique()),
            dex: DexKind::Router,
            amount: 77,
            signature: "our-buy".to_owned(),
            landed_at: Instant::now(),
        });
        assert_eq!(overlay.get(4, &mint).map(|buy| buy.amount), Some(77));
        assert_eq!(overlay.get(5, &mint), None, "a buy belongs to its task");

        overlay.insert(RecentBuy {
            landed_at: Instant::now() - RECENT_TTL,
            ..RecentBuy {
                task_id: 4,
                mint,
                pool: None,
                dex: DexKind::Router,
                amount: 77,
                signature: "our-buy".to_owned(),
                landed_at: Instant::now(),
            }
        });
        assert_eq!(overlay.get(4, &mint), None, "an expired buy is not served");
        assert_eq!(overlay.prune(), 1);
        assert!(overlay.is_empty());
    }

    #[test]
    fn a_sold_position_leaves_the_overlay() {
        let overlay = RecentBuys::new();
        let mint = Pubkey::new_unique();
        overlay.insert(RecentBuy {
            task_id: 4,
            mint,
            pool: None,
            dex: DexKind::Router,
            amount: 77,
            signature: "our-buy".to_owned(),
            landed_at: Instant::now(),
        });
        assert!(overlay.remove(4, &mint).is_some());
        assert_eq!(overlay.get(4, &mint), None);
    }

    #[test]
    fn an_abandoned_buy_leaves_only_its_own_entry() {
        let overlay = RecentBuys::new();
        let mint = Pubkey::new_unique();
        let buy = |signature: &str, amount: u64| RecentBuy {
            task_id: 4,
            mint,
            pool: None,
            dex: DexKind::Router,
            amount,
            signature: signature.to_owned(),
            landed_at: Instant::now(),
        };

        // The buy did not land: it is abandoned by the signature it was sent with.
        overlay.insert(buy("our-buy", 77));
        assert!(overlay.remove_if(4, &mint, "our-buy"));
        assert!(overlay.is_empty());

        // A newer buy of the same token is not undone by a late report.
        overlay.insert(buy("second-buy", 90));
        assert!(!overlay.remove_if(4, &mint, "our-buy"));
        assert_eq!(overlay.get(4, &mint).map(|buy| buy.amount), Some(90));
        assert!(overlay.holds(4, &mint));
        assert!(!overlay.holds(5, &mint), "a buy belongs to its task");
    }

    #[test]
    fn every_copy_path_sees_one_overlay() {
        let (first, second) = (RecentBuys::shared(), RecentBuys::shared());
        assert!(Arc::ptr_eq(&first, &second));
    }
}
