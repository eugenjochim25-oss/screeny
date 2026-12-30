// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Per-trade latency telemetry and the slot-aware kill switch.
//!
//! A copy bot's only meaningful metric is where its microseconds went. The
//! record kept here answers that per trade: which stream won, how long decoding
//! took, how long signing took, what the Sender round trip was, and how many
//! slots the copy was behind. It is deliberately allocation-light and cheap
//! enough to run after the send, never before it.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use tokio::sync::Notify;

use crate::chains::solana::solana_sdk::signature::Signature;

use super::frame::{SlotFrame, SlotStatus, SIGNATURE_LEN};

/// One trade's latency budget, filled in as the trade progresses.
#[derive(Debug, Clone, Default)]
pub struct LatencySample {
    /// The stream that won the race, see [`super::stream::SignalSource::id`].
    pub source: &'static str,
    /// The copied transaction's signature, base58.
    pub signature: String,
    /// The signal's slot, when known.
    pub slot: Option<u64>,
    /// Time spent decoding the binary frame, in microseconds.
    pub decode_us: u64,
    /// Time spent building and signing, in microseconds.
    pub build_sign_us: u64,
    /// Sender's HTTP round trip, in milliseconds.
    pub sender_rtt_ms: u64,
    /// How many slots behind the signal's slot the copy was submitted.
    pub slot_delta: Option<i64>,
    /// Total processing time from frame arrival to POST, in milliseconds.
    pub processing_ms: u64,
    /// How long the live slot's bank had existed when the copy was built:
    /// where inside the roughly 400 ms slot the copy started. `None` until
    /// the first slot lifecycle event arrives.
    pub ms_since_bank_created: Option<u64>,
}

impl LatencySample {
    /// A sample with the signature already rendered.
    pub fn with_signature(signature: [u8; SIGNATURE_LEN]) -> Self {
        Self {
            signature: Signature::from(signature).to_string(),
            ..Self::default()
        }
    }

    /// The sample as one log line.
    pub fn to_log_line(&self) -> String {
        format!(
            "copy_latency source={} signature={} slot={:?} decode_us={} build_sign_us={} sender_rtt_ms={} slot_delta={:?} processing_ms={} ms_since_bank_created={:?}",
            self.source,
            self.signature,
            self.slot,
            self.decode_us,
            self.build_sign_us,
            self.sender_rtt_ms,
            self.slot_delta,
            self.processing_ms,
            self.ms_since_bank_created,
        )
    }
}

/// A bounded ring of the most recent samples, for the dashboard.
#[derive(Debug)]
pub struct LatencyRecorder {
    recent: Mutex<VecDeque<LatencySample>>,
    capacity: usize,
}

impl LatencyRecorder {
    /// Keep the last `capacity` samples.
    pub fn new(capacity: usize) -> Self {
        Self {
            recent: Mutex::new(VecDeque::with_capacity(capacity.min(1_024))),
            capacity: capacity.max(1),
        }
    }

    /// Record one sample, dropping the oldest when full.
    pub fn record(&self, sample: LatencySample) {
        if let Ok(mut recent) = self.recent.lock() {
            if recent.len() == self.capacity {
                recent.pop_front();
            }
            recent.push_back(sample);
        }
    }

    /// The recorded samples, oldest first.
    pub fn recent(&self) -> Vec<LatencySample> {
        self.recent
            .lock()
            .map(|recent| recent.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// How many samples are held.
    pub fn len(&self) -> usize {
        self.recent.lock().map(|recent| recent.len()).unwrap_or(0)
    }

    /// Whether nothing has been recorded yet.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// What the kill switch decided about one copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillSwitchVerdict {
    /// The copy is fresh enough to send.
    Proceed,
    /// The signal is more slots behind than allowed.
    SlotLag {
        /// Observed lag in slots.
        lag: u64,
        /// The configured maximum.
        max: u64,
    },
    /// Building the copy already took longer than allowed.
    Processing {
        /// Observed processing time.
        elapsed_ms: u64,
        /// The configured maximum.
        max_ms: u64,
    },
}

impl KillSwitchVerdict {
    /// Whether the copy may proceed.
    pub fn is_proceed(self) -> bool {
        matches!(self, Self::Proceed)
    }

    /// Why the copy was refused, for the log.
    pub fn reason(self) -> Option<String> {
        match self {
            Self::Proceed => None,
            Self::SlotLag { lag, max } => Some(format!("signal is {lag} slots behind (max {max})")),
            Self::Processing { elapsed_ms, max_ms } => {
                Some(format!("copy took {elapsed_ms} ms to build (max {max_ms})"))
            }
        }
    }
}

/// Refuses a copy that is too late to be worth sending.
///
/// This is the latency half of the existing kill switch: a preconfirmation is
/// only worth acting on while the target transaction is still ahead of the
/// copy. Two independent limits, because they fail differently — slot lag
/// catches a slow stream, processing time catches a slow builder.
#[derive(Debug, Clone, Copy)]
pub struct LatencyKillSwitch {
    /// The maximum allowed slot lag.
    pub max_slot_lag: u64,
    /// The maximum allowed build time in milliseconds.
    pub max_processing_ms: u64,
}

impl Default for LatencyKillSwitch {
    fn default() -> Self {
        Self {
            max_slot_lag: 2,
            max_processing_ms: 250,
        }
    }
}

impl LatencyKillSwitch {
    /// Check a copy about to be submitted.
    ///
    /// `signal_slot` is the slot the target was scheduled in and
    /// `current_slot` the newest slot any stream has reported.
    pub fn check(
        &self,
        signal_slot: u64,
        current_slot: u64,
        processing_ms: u64,
    ) -> KillSwitchVerdict {
        if processing_ms > self.max_processing_ms {
            return KillSwitchVerdict::Processing {
                elapsed_ms: processing_ms,
                max_ms: self.max_processing_ms,
            };
        }
        if current_slot > signal_slot {
            let lag = current_slot - signal_slot;
            if lag > self.max_slot_lag {
                return KillSwitchVerdict::SlotLag {
                    lag,
                    max: self.max_slot_lag,
                };
            }
        }
        KillSwitchVerdict::Proceed
    }

    /// [`Self::check`] against the live slot clock, which also knows whether
    /// the target's slot is already complete.
    ///
    /// A target slot whose bank is frozen can no longer take the copy, so the
    /// copy is at least one slot behind even when no bank-created event has
    /// moved the clock yet.
    pub fn check_live(
        &self,
        signal_slot: u64,
        live: &LiveSlotState,
        processing_ms: u64,
    ) -> KillSwitchVerdict {
        self.check_live_with_budget(signal_slot, live, processing_ms, 0)
    }

    /// [`Self::check_live`] for a copy that is allowed extra time: a router
    /// fallback needs two HTTP round trips, so its build may take up to
    /// `budget_ms` longer than a native copy's. The slot limit is not relaxed —
    /// a late copy is late whichever path built it.
    pub fn check_live_with_budget(
        &self,
        signal_slot: u64,
        live: &LiveSlotState,
        processing_ms: u64,
        budget_ms: u64,
    ) -> KillSwitchVerdict {
        let max_ms = self.max_processing_ms.max(budget_ms);
        if processing_ms > max_ms {
            return KillSwitchVerdict::Processing {
                elapsed_ms: processing_ms,
                max_ms,
            };
        }
        let lag = live.slots_behind(signal_slot);
        if lag > self.max_slot_lag {
            return KillSwitchVerdict::SlotLag {
                lag,
                max: self.max_slot_lag,
            };
        }
        KillSwitchVerdict::Proceed
    }
}

/// The live slot clock, fed by the slot lifecycle notifications of
/// [`super::stream::Ingest`].
///
/// It answers without a lock, so the hot path and every receive loop read it
/// at once. The slot and the moment its bank was created are two words that
/// must be read as one; a sequence counter lets a reader tell whether a
/// writer was in between and retry, instead of waiting for it.
pub struct LiveSlotState {
    epoch: Instant,
    /// Even between updates; odd while a writer holds the clock.
    sequence: AtomicU64,
    slot: AtomicU64,
    /// When the live slot's bank was created, in microseconds since `epoch`.
    slot_started_micros: AtomicU64,
    /// The newest slot reported as frozen.
    frozen_slot: AtomicU64,
    bank_created: Notify,
}

impl Default for LiveSlotState {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveSlotState {
    /// A clock that has not seen a slot yet.
    pub fn new() -> Self {
        Self {
            epoch: Instant::now(),
            sequence: AtomicU64::new(0),
            slot: AtomicU64::new(0),
            slot_started_micros: AtomicU64::new(0),
            frozen_slot: AtomicU64::new(0),
            bank_created: Notify::new(),
        }
    }

    /// Apply one slot lifecycle event.
    pub fn record(&self, frame: SlotFrame) {
        match frame.status {
            SlotStatus::BankCreated => {
                self.advance_to(frame.slot);
                self.bank_created.notify_waiters();
            }
            SlotStatus::BankFrozen => {
                self.frozen_slot.fetch_max(frame.slot, Ordering::AcqRel);
                // The bank is complete, so the chain has moved on to the next
                // slot even when that slot's own event has not arrived.
                self.advance_to(frame.slot.saturating_add(1));
                self.bank_created.notify_waiters();
            }
        }
    }

    /// Move the clock to `slot` when it is newer than the one it shows. A
    /// transaction frame reports its slot without a lifecycle event; the bank
    /// then counts as created when the frame arrived, which understates its
    /// age by at most one slot.
    pub fn observe_slot(&self, slot: u64) {
        self.advance_to(slot);
    }

    /// The slot the chain is in; `0` until the first slot event.
    pub fn current_slot(&self) -> u64 {
        self.read().0
    }

    /// The newest slot reported as frozen; `0` until the first one.
    pub fn frozen_slot(&self) -> u64 {
        self.frozen_slot.load(Ordering::Acquire)
    }

    /// Whether `slot` is complete, so it can no longer take a transaction.
    pub fn is_frozen(&self, slot: u64) -> bool {
        slot != 0 && self.frozen_slot() >= slot
    }

    /// How many slots the chain is past `signal_slot`. A slot that is frozen
    /// is behind by at least one, because its bank cannot take the copy.
    pub fn slots_behind(&self, signal_slot: u64) -> u64 {
        let current = self.current_slot();
        let frozen = u64::from(self.is_frozen(signal_slot));
        current.saturating_sub(signal_slot).max(frozen)
    }

    /// How long the live slot's bank has existed, until the first event.
    pub fn ms_since_bank_created(&self) -> Option<u64> {
        let (slot, started_micros) = self.read();
        (slot != 0).then(|| self.now_micros().saturating_sub(started_micros) / 1_000)
    }

    /// Finish once a bank was created for a slot after `slot`.
    ///
    /// A rebroadcast waits on this instead of a timer: the next attempt belongs
    /// into the next slot, and the leader's `bank_created` is the moment that
    /// slot opens.
    pub async fn wait_for_bank_created_after(&self, slot: u64) {
        loop {
            // Register before looking, so the event cannot land in between.
            let notified = self.bank_created.notified();
            if self.current_slot() > slot {
                return;
            }
            notified.await;
        }
    }

    fn now_micros(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }

    fn advance_to(&self, slot: u64) {
        loop {
            let (current, _) = self.read();
            if slot <= current {
                return;
            }
            let started = self.now_micros();
            if self.write(slot, started) {
                return;
            }
            // Another writer moved the clock meanwhile; look again.
        }
    }

    /// Take the clock for a write; `false` when another writer holds it.
    fn write(&self, slot: u64, started_micros: u64) -> bool {
        let mut sequence = self.sequence.load(Ordering::Relaxed);
        loop {
            if sequence % 2 == 1 {
                return false;
            }
            match self.sequence.compare_exchange_weak(
                sequence,
                sequence + 1,
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(current) => sequence = current,
            }
        }
        self.slot.store(slot, Ordering::Relaxed);
        self.slot_started_micros
            .store(started_micros, Ordering::Relaxed);
        self.sequence.fetch_add(1, Ordering::Release);
        true
    }

    /// The slot and the moment its bank was created, as one consistent pair.
    fn read(&self) -> (u64, u64) {
        for _ in 0..16 {
            let before = self.sequence.load(Ordering::Acquire);
            if before % 2 == 1 {
                std::hint::spin_loop();
                continue;
            }
            let slot = self.slot.load(Ordering::Acquire);
            let started_micros = self.slot_started_micros.load(Ordering::Acquire);
            if self.sequence.load(Ordering::Acquire) == before {
                return (slot, started_micros);
            }
        }
        (
            self.slot.load(Ordering::Relaxed),
            self.slot_started_micros.load(Ordering::Relaxed),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn a_sample_renders_one_parseable_log_line() {
        let mut sample = LatencySample::with_signature([7u8; SIGNATURE_LEN]);
        sample.source = "preconf_helius";
        sample.slot = Some(300);
        sample.decode_us = 12;
        sample.build_sign_us = 40;
        sample.sender_rtt_ms = 55;
        sample.slot_delta = Some(1);
        sample.processing_ms = 70;
        let line = sample.to_log_line();
        assert!(line.contains("source=preconf_helius"));
        assert!(line.contains("decode_us=12"));
        assert!(line.contains("sender_rtt_ms=55"));
        assert!(line.contains("slot_delta=Some(1)"));
    }

    #[test]
    fn the_recorder_keeps_only_the_newest_samples() {
        let recorder = LatencyRecorder::new(2);
        for index in 0..5u64 {
            let mut sample = LatencySample::with_signature([1u8; SIGNATURE_LEN]);
            sample.slot = Some(index);
            recorder.record(sample);
        }
        assert_eq!(recorder.len(), 2);
        let slots: Vec<Option<u64>> = recorder.recent().iter().map(|s| s.slot).collect();
        assert_eq!(slots, vec![Some(3), Some(4)]);
    }

    #[test]
    fn a_fresh_copy_proceeds() {
        let switch = LatencyKillSwitch::default();
        assert!(switch.check(100, 100, 50).is_proceed());
        assert!(switch.check(100, 102, 50).is_proceed());
    }

    #[test]
    fn a_signal_more_than_two_slots_behind_is_refused() {
        let switch = LatencyKillSwitch::default();
        let verdict = switch.check(100, 103, 10);
        assert_eq!(verdict, KillSwitchVerdict::SlotLag { lag: 3, max: 2 });
        assert!(verdict.reason().unwrap().contains("3 slots"));
    }

    #[test]
    fn a_slow_build_is_refused_before_the_slot_check() {
        let switch = LatencyKillSwitch::default();
        let verdict = switch.check(100, 200, 251);
        assert_eq!(
            verdict,
            KillSwitchVerdict::Processing {
                elapsed_ms: 251,
                max_ms: 250
            }
        );
        assert!(verdict.reason().unwrap().contains("251 ms"));
    }

    #[test]
    fn a_current_slot_behind_the_signal_slot_is_not_a_lag() {
        let switch = LatencyKillSwitch::default();
        assert!(switch.check(100, 90, 10).is_proceed());
    }

    fn slot_frame(slot: u64, status: SlotStatus) -> SlotFrame {
        SlotFrame { slot, status }
    }

    #[test]
    fn the_live_slot_clock_follows_bank_created_and_bank_frozen() {
        let slots = LiveSlotState::new();
        assert_eq!(
            slots.current_slot(),
            0,
            "no slot is live before the first event"
        );
        assert_eq!(slots.ms_since_bank_created(), None);
        assert!(!slots.is_frozen(300));

        slots.record(slot_frame(300, SlotStatus::BankCreated));
        assert_eq!(slots.current_slot(), 300);
        assert_eq!(slots.ms_since_bank_created(), Some(0));
        assert!(
            !slots.is_frozen(300),
            "a created bank is still taking transactions"
        );

        // A frozen bank is complete, so the chain is in the next slot.
        slots.record(slot_frame(300, SlotStatus::BankFrozen));
        assert!(slots.is_frozen(300));
        assert!(!slots.is_frozen(301));
        assert_eq!(slots.current_slot(), 301);

        // An older event never moves the clock back.
        slots.record(slot_frame(302, SlotStatus::BankFrozen));
        slots.record(slot_frame(301, SlotStatus::BankCreated));
        assert_eq!(slots.current_slot(), 303);
        assert_eq!(slots.frozen_slot(), 302);
    }

    #[tokio::test]
    async fn a_bank_created_for_a_later_slot_wakes_whoever_waits_for_the_next_slot() {
        let slots = Arc::new(LiveSlotState::new());
        slots.record(slot_frame(301, SlotStatus::BankCreated));

        let waiter = {
            let slots = Arc::clone(&slots);
            tokio::spawn(async move { slots.wait_for_bank_created_after(301).await })
        };
        tokio::task::yield_now().await;
        assert!(
            !waiter.is_finished(),
            "the current slot does not wake the waiter"
        );

        // An out-of-order event for an older slot changes nothing.
        slots.record(slot_frame(300, SlotStatus::BankFrozen));
        tokio::task::yield_now().await;
        assert_eq!(slots.current_slot(), 301);
        assert!(
            !waiter.is_finished(),
            "a stale event does not wake the waiter"
        );

        slots.record(slot_frame(302, SlotStatus::BankCreated));
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("woken by the next bank")
            .expect("task");

        // The clock is already past slot 301, so a waiter for the bank after
        // 301 returns at once, without another event.
        tokio::time::timeout(
            Duration::from_secs(1),
            slots.wait_for_bank_created_after(301),
        )
        .await
        .expect("already past the awaited slot");

        // A frozen bank opens the next slot just the same.
        let waiter = {
            let slots = Arc::clone(&slots);
            tokio::spawn(async move { slots.wait_for_bank_created_after(302).await })
        };
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        slots.record(slot_frame(302, SlotStatus::BankFrozen));
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("woken by the frozen bank")
            .expect("task");
    }

    #[test]
    fn the_kill_switch_measures_the_lag_against_the_live_slot_clock() {
        let switch = LatencyKillSwitch::default();
        let slots = LiveSlotState::new();
        // No slot event yet: the live clock knows nothing, so nothing is refused.
        assert!(switch.check_live(100, &slots, 10).is_proceed());

        slots.record(slot_frame(100, SlotStatus::BankCreated));
        assert!(switch.check_live(100, &slots, 10).is_proceed());

        // A frozen target slot is complete: the copy can only land one slot on.
        slots.record(slot_frame(100, SlotStatus::BankFrozen));
        assert_eq!(
            LatencyKillSwitch {
                max_slot_lag: 0,
                max_processing_ms: 250
            }
            .check_live(100, &slots, 10),
            KillSwitchVerdict::SlotLag { lag: 1, max: 0 }
        );
        assert!(switch.check_live(100, &slots, 10).is_proceed());

        slots.record(slot_frame(103, SlotStatus::BankCreated));
        assert_eq!(
            switch.check_live(100, &slots, 10),
            KillSwitchVerdict::SlotLag { lag: 3, max: 2 }
        );
    }

    #[test]
    fn a_routed_copy_may_take_its_route_budget_but_no_more_slot_lag() {
        use crate::helius::router::ROUTE_BUDGET_MS;
        let switch = LatencyKillSwitch::default();
        let slots = LiveSlotState::new();
        slots.record(slot_frame(100, SlotStatus::BankCreated));

        // A native copy is refused after 250 ms; a routed one is allowed its
        // three second route budget.
        assert_eq!(
            switch.check_live(100, &slots, 400),
            KillSwitchVerdict::Processing {
                elapsed_ms: 400,
                max_ms: 250
            }
        );
        assert!(switch
            .check_live_with_budget(100, &slots, 400, ROUTE_BUDGET_MS)
            .is_proceed());
        assert_eq!(
            switch.check_live_with_budget(100, &slots, ROUTE_BUDGET_MS + 1, ROUTE_BUDGET_MS),
            KillSwitchVerdict::Processing {
                elapsed_ms: ROUTE_BUDGET_MS + 1,
                max_ms: ROUTE_BUDGET_MS
            }
        );

        // The extra time does not buy an extra slot.
        slots.record(slot_frame(103, SlotStatus::BankCreated));
        assert_eq!(
            switch.check_live_with_budget(100, &slots, 10, ROUTE_BUDGET_MS),
            KillSwitchVerdict::SlotLag { lag: 3, max: 2 }
        );
    }

    #[test]
    fn a_sample_reports_how_old_the_live_slot_was() {
        let mut sample = LatencySample::with_signature([7u8; SIGNATURE_LEN]);
        assert_eq!(sample.ms_since_bank_created, None);
        sample.ms_since_bank_created = Some(12);
        assert!(sample
            .to_log_line()
            .contains("ms_since_bank_created=Some(12)"));
    }
}
