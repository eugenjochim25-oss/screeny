// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! The technical switch: when Screeny may open a new position, and when it must not.
//!
//! It only ever keeps new openings back. A close is never blocked: a position whose
//! source is gone has to come out, whatever the connection looks like.
//!
//! Openings are refused while
//!
//! - the fill stream is not connected or has been silent for more than 30 seconds,
//! - the state of the source or of the user's own account is missing or older than
//!   30 seconds,
//! - the exchange failed three times in a row; the pause lasts 60 seconds after the
//!   last of those errors. A success in between starts the count again; it does not
//!   lift a running pause.

use std::sync::{Mutex, PoisonError};

use serde::Serialize;

use super::mirror::SkipReason;
use super::state::SharedState;

/// How long the fill stream may be silent before openings stop.
pub const STREAM_SILENCE_MS: i64 = 30_000;
/// How old the state of the source or of the account may be before openings stop.
pub const STATE_MAX_AGE_MS: i64 = 30_000;
/// How many exchange errors in a row pause the openings.
pub const EXCHANGE_ERRORS_BEFORE_PAUSE: u32 = 3;
/// How long the exchange pause lasts after the last error that triggered it.
pub const EXCHANGE_PAUSE_MS: i64 = 60_000;

/// What the guards know, for the status page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct GuardStatus {
    pub connected: bool,
    /// When the last message of the stream arrived; zero if there was none.
    pub last_stream_message_ms: i64,
    /// The exchange errors since the last success.
    pub consecutive_errors: u32,
    /// Until when openings are paused; zero if they are not.
    pub paused_until_ms: i64,
}

/// The health of the stream and of the path to the exchange.
#[derive(Debug, Default)]
pub struct Guards {
    inner: Mutex<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    connected: bool,
    last_stream_message_ms: i64,
    consecutive_errors: u32,
    paused_until_ms: i64,
}

impl Guards {
    /// Guards that have seen nothing yet: nothing is connected, so nothing opens.
    pub fn new() -> Self {
        Self::default()
    }

    /// The stream has subscribed.
    pub fn record_connected(&self) {
        lock(&self.inner).connected = true;
    }

    /// The stream has dropped its connection.
    pub fn record_disconnected(&self) {
        lock(&self.inner).connected = false;
    }

    /// A message arrived on the stream at `now_ms`.
    pub fn record_stream_message(&self, now_ms: i64) {
        lock(&self.inner).last_stream_message_ms = now_ms;
    }

    /// A request to the exchange failed at `now_ms`.
    pub fn record_exchange_error(&self, now_ms: i64) {
        let mut inner = lock(&self.inner);
        inner.consecutive_errors = inner.consecutive_errors.saturating_add(1);
        if inner.consecutive_errors >= EXCHANGE_ERRORS_BEFORE_PAUSE {
            // Every further error of the burst moves the end of the pause along.
            inner.paused_until_ms = now_ms.saturating_add(EXCHANGE_PAUSE_MS);
        }
    }

    /// A request to the exchange succeeded.
    pub fn record_exchange_ok(&self) {
        lock(&self.inner).consecutive_errors = 0;
    }

    /// Whether a position may be opened for the source `address` at `now_ms`.
    pub fn can_open(
        &self,
        now_ms: i64,
        state: &SharedState,
        address: &str,
    ) -> Result<(), SkipReason> {
        self.check(now_ms, state, address, true)
    }

    /// The same for a dry run: a paper task does not trade on the account, so the
    /// state of the account is not needed. Everything else is checked as before.
    pub fn can_open_without_account(
        &self,
        now_ms: i64,
        state: &SharedState,
        address: &str,
    ) -> Result<(), SkipReason> {
        self.check(now_ms, state, address, false)
    }

    fn check(
        &self,
        now_ms: i64,
        state: &SharedState,
        address: &str,
        needs_account: bool,
    ) -> Result<(), SkipReason> {
        let inner = lock(&self.inner);
        let last_message = inner.last_stream_message_ms;
        let paused_until = inner.paused_until_ms;
        if !inner.connected || last_message == 0 || now_ms - last_message > STREAM_SILENCE_MS {
            return Err(SkipReason::StreamStale);
        }
        if paused_until > now_ms {
            return Err(SkipReason::ExchangePaused);
        }
        // The lock is not needed for the lookups in the shared state.
        drop(inner);

        let source_at = state.source_fetched_at(address);
        if !is_fresh(source_at, now_ms) {
            return Err(SkipReason::StateStale);
        }
        if needs_account {
            let account_at = state.account().map(|account| account.fetched_at_ms);
            if !is_fresh(account_at, now_ms) {
                return Err(SkipReason::StateStale);
            }
        }
        Ok(())
    }

    /// What the guards know right now.
    pub fn status(&self) -> GuardStatus {
        let inner = lock(&self.inner);
        GuardStatus {
            connected: inner.connected,
            last_stream_message_ms: inner.last_stream_message_ms,
            consecutive_errors: inner.consecutive_errors,
            paused_until_ms: inner.paused_until_ms,
        }
    }
}

/// A state fetched at `fetched_at_ms` exists and is not older than allowed at
/// `now_ms`. A timestamp from the future counts as fresh.
fn is_fresh(fetched_at_ms: Option<i64>, now_ms: i64) -> bool {
    fetched_at_ms.is_some_and(|at| now_ms - at <= STATE_MAX_AGE_MS)
}

/// A poisoned lock still holds usable data: the guards only count and compare.
fn lock<T>(lock: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::perps::info::AccountState;

    const NOW: i64 = 1_700_000_000_000;
    const SOURCE: &str = "0x1111111111111111111111111111111111111111";

    fn account(fetched_at_ms: i64) -> AccountState {
        AccountState {
            positions: Vec::new(),
            account_value: 5_000.0,
            total_margin_used: 0.0,
            withdrawable: 5_000.0,
            fetched_at_ms,
            spot_collateral: false,
        }
    }

    /// A state whose source and account were fetched at the given times.
    fn state(source_at: Option<i64>, account_at: Option<i64>) -> SharedState {
        let state = SharedState::new();
        if let Some(at) = source_at {
            state.set_source(SOURCE, account(at));
        }
        if let Some(at) = account_at {
            state.set_account(account(at));
        }
        state
    }

    /// Guards with a connected stream that spoke at `now`, and a state fetched at
    /// `now`.
    fn healthy(now: i64) -> (Guards, SharedState) {
        let guards = Guards::new();
        guards.record_connected();
        guards.record_stream_message(now);
        (guards, state(Some(now), Some(now)))
    }

    /// Bring the stream and the state up to `at`, so that at that moment only the
    /// exchange guard has a say.
    fn refresh(guards: &Guards, state: &SharedState, at: i64) {
        guards.record_stream_message(at);
        state.set_source(SOURCE, account(at));
        state.set_account(account(at));
    }

    #[test]
    fn a_connected_stream_with_fresh_states_allows_an_opening() {
        let (guards, state) = healthy(NOW);
        assert_eq!(guards.can_open(NOW, &state, SOURCE), Ok(()));
        // The source address is matched in any case.
        assert_eq!(guards.can_open(NOW, &state, &SOURCE.to_uppercase()), Ok(()));
    }

    #[test]
    fn without_a_connection_nothing_is_opened() {
        let guards = Guards::new();
        let state = state(Some(NOW), Some(NOW));
        assert_eq!(
            guards.can_open(NOW, &state, SOURCE),
            Err(SkipReason::StreamStale)
        );

        guards.record_connected();
        assert_eq!(
            guards.can_open(NOW, &state, SOURCE),
            Err(SkipReason::StreamStale),
            "connected, but not a single message yet"
        );

        guards.record_stream_message(NOW);
        assert_eq!(guards.can_open(NOW, &state, SOURCE), Ok(()));

        guards.record_disconnected();
        assert_eq!(
            guards.can_open(NOW, &state, SOURCE),
            Err(SkipReason::StreamStale)
        );
    }

    #[test]
    fn a_stream_silent_for_more_than_thirty_seconds_blocks_openings() {
        let (guards, state) = healthy(NOW);
        assert_eq!(guards.can_open(NOW + 30_000, &state, SOURCE), Ok(()));
        assert_eq!(
            guards.can_open(NOW + 30_001, &state, SOURCE),
            Err(SkipReason::StreamStale)
        );

        // A new message helps only together with data that is fresh as well: the
        // state of this test is from `NOW` and has become too old by now.
        guards.record_stream_message(NOW + 30_001);
        assert_eq!(
            guards.can_open(NOW + 30_001, &state, SOURCE),
            Err(SkipReason::StateStale)
        );
        refresh(&guards, &state, NOW + 30_001);
        assert_eq!(guards.can_open(NOW + 30_001, &state, SOURCE), Ok(()));
    }

    #[test]
    fn a_message_does_not_need_a_connection_event_first_but_needs_the_stream() {
        // The order of the stream's own events is kept by the caller; a message on a
        // stream that was never announced as connected still counts as silence.
        let guards = Guards::new();
        guards.record_stream_message(NOW);
        let state = state(Some(NOW), Some(NOW));
        assert_eq!(
            guards.can_open(NOW, &state, SOURCE),
            Err(SkipReason::StreamStale)
        );
    }

    #[test]
    fn state_older_than_thirty_seconds_blocks_openings() {
        let (guards, _) = healthy(NOW);
        assert_eq!(
            guards.can_open(NOW, &state(Some(NOW - 30_000), Some(NOW)), SOURCE),
            Ok(())
        );
        assert_eq!(
            guards.can_open(NOW, &state(Some(NOW - 30_001), Some(NOW)), SOURCE),
            Err(SkipReason::StateStale)
        );
        assert_eq!(
            guards.can_open(NOW, &state(Some(NOW), Some(NOW - 30_001)), SOURCE),
            Err(SkipReason::StateStale)
        );
    }

    #[test]
    fn a_missing_state_blocks_openings() {
        let (guards, _) = healthy(NOW);
        assert_eq!(
            guards.can_open(NOW, &state(None, Some(NOW)), SOURCE),
            Err(SkipReason::StateStale)
        );
        assert_eq!(
            guards.can_open(NOW, &state(Some(NOW), None), SOURCE),
            Err(SkipReason::StateStale)
        );
        // The state of another source is not this source's state.
        let other = "0x2222222222222222222222222222222222222222";
        assert_eq!(
            guards.can_open(NOW, &state(Some(NOW), Some(NOW)), other),
            Err(SkipReason::StateStale)
        );
    }

    #[test]
    fn three_exchange_errors_in_a_row_pause_openings_for_sixty_seconds() {
        let (guards, state) = healthy(NOW);
        guards.record_exchange_error(NOW + 1);
        guards.record_exchange_error(NOW + 2);
        assert_eq!(guards.can_open(NOW + 2, &state, SOURCE), Ok(()));
        assert_eq!(guards.status().consecutive_errors, 2);

        guards.record_exchange_error(NOW + 3);
        assert_eq!(
            guards.status().paused_until_ms,
            NOW + 3 + EXCHANGE_PAUSE_MS
        );
        assert_eq!(
            guards.can_open(NOW + 3, &state, SOURCE),
            Err(SkipReason::ExchangePaused)
        );

        // The pause ends 60 seconds after the third error. By then the stream and
        // the state of `healthy` are long stale, so they are brought up to date.
        refresh(&guards, &state, NOW + 60_002);
        assert_eq!(
            guards.can_open(NOW + 60_002, &state, SOURCE),
            Err(SkipReason::ExchangePaused)
        );
        refresh(&guards, &state, NOW + 60_003);
        assert_eq!(guards.can_open(NOW + 60_003, &state, SOURCE), Ok(()));
    }

    #[test]
    fn a_success_between_errors_starts_the_count_again() {
        let (guards, state) = healthy(NOW);
        guards.record_exchange_error(NOW + 1);
        guards.record_exchange_error(NOW + 2);
        guards.record_exchange_ok();
        assert_eq!(guards.status().consecutive_errors, 0);
        guards.record_exchange_error(NOW + 3);
        guards.record_exchange_error(NOW + 4);
        assert_eq!(guards.can_open(NOW + 4, &state, SOURCE), Ok(()));
        assert_eq!(guards.status().paused_until_ms, 0);

        guards.record_exchange_error(NOW + 5);
        assert_eq!(
            guards.can_open(NOW + 5, &state, SOURCE),
            Err(SkipReason::ExchangePaused)
        );
    }

    #[test]
    fn an_error_during_the_pause_extends_it() {
        let (guards, state) = healthy(NOW);
        for at in [NOW + 1, NOW + 2, NOW + 3] {
            guards.record_exchange_error(at);
        }
        guards.record_exchange_error(NOW + 30);
        assert_eq!(
            guards.status().paused_until_ms,
            NOW + 30 + EXCHANGE_PAUSE_MS
        );
        // The first pause would have ended at `NOW + 60_003`; the fourth error has
        // moved its end to `NOW + 60_030`.
        refresh(&guards, &state, NOW + 60_004);
        assert_eq!(
            guards.can_open(NOW + 60_004, &state, SOURCE),
            Err(SkipReason::ExchangePaused)
        );
        refresh(&guards, &state, NOW + 60_030);
        assert_eq!(guards.can_open(NOW + 60_030, &state, SOURCE), Ok(()));
    }

    #[test]
    fn a_success_does_not_lift_the_pause_but_stops_the_count() {
        let (guards, state) = healthy(NOW);
        for at in [NOW + 1, NOW + 2, NOW + 3] {
            guards.record_exchange_error(at);
        }
        guards.record_exchange_ok();
        assert_eq!(guards.status().consecutive_errors, 0);
        assert_eq!(
            guards.status().paused_until_ms,
            NOW + 3 + EXCHANGE_PAUSE_MS
        );
        assert_eq!(
            guards.can_open(NOW + 10, &state, SOURCE),
            Err(SkipReason::ExchangePaused)
        );
        refresh(&guards, &state, NOW + 60_002);
        assert_eq!(
            guards.can_open(NOW + 60_002, &state, SOURCE),
            Err(SkipReason::ExchangePaused)
        );
        refresh(&guards, &state, NOW + 60_003);
        assert_eq!(guards.can_open(NOW + 60_003, &state, SOURCE), Ok(()));

        // After the pause the count starts from zero again.
        guards.record_exchange_error(NOW + 60_004);
        guards.record_exchange_error(NOW + 60_005);
        assert_eq!(guards.can_open(NOW + 60_005, &state, SOURCE), Ok(()));
    }

    #[test]
    fn the_stream_is_checked_before_the_exchange() {
        let (guards, state) = healthy(NOW);
        for at in [NOW + 1, NOW + 2, NOW + 3] {
            guards.record_exchange_error(at);
        }
        guards.record_disconnected();
        assert_eq!(
            guards.can_open(NOW + 4, &state, SOURCE),
            Err(SkipReason::StreamStale)
        );
    }

    #[test]
    fn the_status_shows_what_the_guards_know() {
        let guards = Guards::new();
        assert_eq!(
            guards.status(),
            GuardStatus {
                connected: false,
                last_stream_message_ms: 0,
                consecutive_errors: 0,
                paused_until_ms: 0,
            }
        );

        guards.record_connected();
        guards.record_stream_message(NOW + 5);
        guards.record_exchange_error(NOW + 6);
        let status = guards.status();
        assert_eq!(
            status,
            GuardStatus {
                connected: true,
                last_stream_message_ms: NOW + 5,
                consecutive_errors: 1,
                paused_until_ms: 0,
            }
        );
        assert_eq!(
            serde_json::to_value(status).unwrap(),
            serde_json::json!({
                "connected": true,
                "last_stream_message_ms": NOW + 5,
                "consecutive_errors": 1,
                "paused_until_ms": 0,
            })
        );
    }

    #[test]
    fn the_guards_can_be_shared_between_threads() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Guards>();
    }

    #[test]
    fn a_dry_run_does_not_need_the_state_of_an_account() {
        let (guards, _) = healthy(NOW);
        let without_account = state(Some(NOW), None);

        assert_eq!(
            guards.can_open(NOW, &without_account, SOURCE),
            Err(SkipReason::StateStale)
        );
        assert_eq!(
            guards.can_open_without_account(NOW, &without_account, SOURCE),
            Ok(())
        );
    }

    #[test]
    fn a_dry_run_still_needs_a_fresh_source_a_live_stream_and_a_working_exchange() {
        let (guards, _) = healthy(NOW);

        assert_eq!(
            guards.can_open_without_account(NOW, &state(None, None), SOURCE),
            Err(SkipReason::StateStale)
        );
        assert_eq!(
            guards.can_open_without_account(NOW, &state(Some(NOW - 30_001), None), SOURCE),
            Err(SkipReason::StateStale)
        );
        assert_eq!(
            guards.can_open_without_account(NOW, &state(Some(NOW), None), SOURCE),
            Ok(())
        );

        guards.record_disconnected();
        assert_eq!(
            guards.can_open_without_account(NOW, &state(Some(NOW), None), SOURCE),
            Err(SkipReason::StreamStale)
        );
        guards.record_connected();
        for at in [NOW + 1, NOW + 2, NOW + 3] {
            guards.record_exchange_error(at);
        }
        assert_eq!(
            guards.can_open_without_account(NOW + 4, &state(Some(NOW), None), SOURCE),
            Err(SkipReason::ExchangePaused)
        );
    }
}
