// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! What the module knows at any moment: the markets, the prices, the state of every
//! watched wallet and the state of the user's own account.
//!
//! The state is shared between the stream, the executor and the reconciler. Every
//! lock is held for one lookup or one assignment and never across an `await`.

use std::collections::HashMap;
use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use super::info::{AccountState, ExchangePosition, MarketInfo};

/// The prices of one moment.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Mids {
    pub prices: HashMap<String, f64>,
    /// When these prices arrived, in milliseconds since the epoch.
    pub at_ms: i64,
}

/// The shared knowledge of the perps module.
#[derive(Debug, Default)]
pub struct SharedState {
    markets: RwLock<HashMap<String, MarketInfo>>,
    mids: RwLock<Mids>,
    sources: RwLock<HashMap<String, AccountState>>,
    account: RwLock<Option<AccountState>>,
}

/// A poisoned lock still holds usable data: the state is replaced as a whole, so a
/// panic in one writer must not stop every later reader.
fn read<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(PoisonError::into_inner)
}

fn write<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(PoisonError::into_inner)
}

impl SharedState {
    /// A state that knows nothing yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the market list.
    pub fn set_markets(&self, markets: Vec<MarketInfo>) {
        *write(&self.markets) = markets
            .into_iter()
            .map(|market| (market.coin.clone(), market))
            .collect();
    }

    /// The market `coin`, if it is known.
    pub fn market(&self, coin: &str) -> Option<MarketInfo> {
        read(&self.markets).get(coin).cloned()
    }

    /// Replace the prices and record when they arrived.
    pub fn set_mids(&self, prices: HashMap<String, f64>, at_ms: i64) {
        *write(&self.mids) = Mids { prices, at_ms };
    }

    /// The mid price of `coin`, if it is known.
    pub fn mid(&self, coin: &str) -> Option<f64> {
        read(&self.mids).prices.get(coin).copied()
    }

    /// When the prices arrived, in milliseconds since the epoch.
    pub fn mids_at_ms(&self) -> i64 {
        read(&self.mids).at_ms
    }

    /// Replace the state of the watched wallet `address`.
    pub fn set_source(&self, address: &str, state: AccountState) {
        write(&self.sources).insert(address.to_ascii_lowercase(), state);
    }

    /// The position the watched wallet `address` holds in `coin`.
    pub fn source_position(&self, address: &str, coin: &str) -> Option<ExchangePosition> {
        read(&self.sources)
            .get(&address.to_ascii_lowercase())?
            .position(coin)
            .cloned()
    }

    /// The leverage the watched wallet `address` uses for `coin`. The exchange keeps
    /// reporting it for a coin after the position was closed.
    pub fn source_leverage(&self, address: &str, coin: &str) -> Option<u32> {
        read(&self.sources)
            .get(&address.to_ascii_lowercase())?
            .position(coin)
            .map(|position| position.leverage)
    }

    /// When the state of the watched wallet `address` was fetched.
    pub fn source_fetched_at(&self, address: &str) -> Option<i64> {
        read(&self.sources)
            .get(&address.to_ascii_lowercase())
            .map(|state| state.fetched_at_ms)
    }

    /// Replace the state of the user's own account.
    pub fn set_account(&self, state: AccountState) {
        *write(&self.account) = Some(state);
    }

    /// The state of the user's own account, if it was fetched.
    pub fn account(&self) -> Option<AccountState> {
        read(&self.account).clone()
    }

    /// The position the user's own account holds in `coin`.
    pub fn account_position(&self, coin: &str) -> Option<ExchangePosition> {
        read(&self.account).as_ref()?.position(coin).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::perps::info::{parse_clearinghouse, parse_meta};

    const USER: &str = "0x1111111111111111111111111111111111111111";
    const OTHER: &str = "0x2222222222222222222222222222222222222222";
    const META: &str = include_str!("../../tests/fixtures/perps/meta.json");
    const CLEARINGHOUSE: &str = include_str!("../../tests/fixtures/perps/clearinghouse.json");

    fn account() -> AccountState {
        parse_clearinghouse(
            &serde_json::from_str(CLEARINGHOUSE).unwrap(),
            1_700_000_000_000,
        )
        .unwrap()
    }

    #[test]
    fn a_new_state_knows_nothing() {
        let state = SharedState::new();
        assert_eq!(state.market("BTC"), None);
        assert_eq!(state.mid("BTC"), None);
        assert_eq!(state.source_position(USER, "BTC"), None);
        assert_eq!(state.source_leverage(USER, "BTC"), None);
        assert_eq!(state.source_fetched_at(USER), None);
        assert_eq!(state.account(), None);
        assert_eq!(state.account_position("BTC"), None);
    }

    #[test]
    fn markets_are_looked_up_by_coin() {
        let state = SharedState::new();
        state.set_markets(parse_meta(&serde_json::from_str(META).unwrap()).unwrap());
        let btc = state.market("BTC").expect("BTC market");
        assert_eq!((btc.asset, btc.sz_decimals, btc.max_leverage), (0, 5, 40));
        assert_eq!(state.market("DOGE"), None);
    }

    #[test]
    fn prices_are_looked_up_by_coin_and_carry_their_time() {
        let state = SharedState::new();
        state.set_mids(HashMap::from([("BTC".to_string(), 47057.5)]), 1_700_000_000_000);
        assert_eq!(state.mid("BTC"), Some(47057.5));
        assert_eq!(state.mid("ETH"), None);
        assert_eq!(state.mids_at_ms(), 1_700_000_000_000);
    }

    #[test]
    fn a_source_is_known_by_its_address_in_any_case() {
        let state = SharedState::new();
        state.set_source(&USER.to_uppercase(), account());
        let position = state
            .source_position(USER, "BTC")
            .expect("BTC position of the source");
        assert_eq!(position.szi, -0.5);
        assert_eq!(state.source_leverage(USER, "BTC"), Some(10));
        assert_eq!(state.source_leverage(USER, "ETH"), Some(20));
        assert_eq!(state.source_leverage(USER, "DOGE"), None);
        assert_eq!(state.source_fetched_at(USER), Some(1_700_000_000_000));
        assert_eq!(state.source_position(OTHER, "BTC"), None);
    }

    #[test]
    fn a_later_source_state_replaces_the_earlier_one() {
        let state = SharedState::new();
        state.set_source(USER, account());
        let mut later = account();
        later.fetched_at_ms = 1_700_000_006_000;
        later.positions.retain(|position| position.coin != "BTC");
        state.set_source(USER, later);
        assert_eq!(state.source_position(USER, "BTC"), None);
        assert_eq!(state.source_fetched_at(USER), Some(1_700_000_006_000));
    }

    #[test]
    fn the_own_account_is_kept_with_its_positions() {
        let state = SharedState::new();
        state.set_account(account());
        let own = state.account().expect("own account");
        assert_eq!(own.account_value, 5000.0);
        assert_eq!(state.account_position("ETH").unwrap().szi, 10.0);
        assert_eq!(state.account_position("DOGE"), None);
    }

    #[test]
    fn the_state_can_be_shared_between_threads() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<SharedState>();
    }
}
