// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Lock-free, two-stage signature deduplication for the stream race.
//!
//! Three Helius streams deliver the same transaction at different speeds, and
//! the fastest one carries the least information: a preconfirmation frame is a
//! raw wire transaction with no `meta`, so a target that swaps through a router
//! (Jupiter, Trojan, Axiom, Photon) exposes a CPI the top-level decoder cannot
//! read. A one-stage table would remember that signature as "seen" and block the
//! LaserStream delivery that *does* carry `meta`, losing the copy entirely.
//!
//! The table therefore separates two facts:
//!
//! * [`SignatureDedupe::record_attempt`] — a signal was seen, but nothing
//!   executable came out of it. It never blocks a later claim.
//! * [`SignatureDedupe::claim`] — an executable swap intent was produced and the
//!   copy is being executed. This succeeds exactly once per signature.
//!
//! The map is a `DashMap`, so a busy receive loop contends only on the shard it
//! touches, never on a mutex guarding the whole table.

use std::time::{Duration, Instant};

use dashmap::DashMap;

use super::frame::SIGNATURE_LEN;

/// How far a signature has been taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Seen, but no executable intent could be decoded from it yet.
    Attempted,
    /// An executable intent was decoded and handed to the executor.
    Claimed,
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    seen: Instant,
    stage: Stage,
}

/// A signature table that remembers, per signature, whether it was merely seen
/// or actually claimed, with a TTL and a hard capacity bound.
///
/// Both bounds matter: without the TTL a long-running bot grows forever, and
/// without the capacity bound a burst of unrelated transactions could push the
/// table past what the process can hold before the next sweep.
#[derive(Debug)]
pub struct SignatureDedupe {
    seen: DashMap<[u8; SIGNATURE_LEN], Entry>,
    ttl: Duration,
    capacity: usize,
}

impl SignatureDedupe {
    /// A table that forgets a signature `ttl` after it was first seen and never
    /// holds more than `capacity` entries.
    pub fn new(ttl: Duration, capacity: usize) -> Self {
        Self {
            seen: DashMap::new(),
            ttl,
            capacity: capacity.max(1),
        }
    }

    /// Record that a signal for `signature` arrived without an executable intent.
    ///
    /// Returns whether this is the first thing recorded for the signature. A
    /// repeat is a no-op: an attempt never upgrades, never extends the TTL and
    /// never blocks a claim.
    pub fn record_attempt(&self, signature: [u8; SIGNATURE_LEN]) -> bool {
        self.record_attempt_at(signature, Instant::now())
    }

    /// [`Self::record_attempt`] against an explicit clock, for tests.
    pub fn record_attempt_at(&self, signature: [u8; SIGNATURE_LEN], now: Instant) -> bool {
        if let Some(entry) = self.seen.get(&signature) {
            return self.is_expired(&entry, now);
        }
        self.insert(signature, now, Stage::Attempted);
        true
    }

    /// Claim `signature` for execution.
    ///
    /// Returns `true` exactly once: the first call that finds the signature
    /// unclaimed — whether it was never seen or merely attempted — wins. Later
    /// calls return `false`, which is what keeps three streams from copying the
    /// same target trade three times.
    pub fn claim(&self, signature: [u8; SIGNATURE_LEN]) -> bool {
        self.claim_at(signature, Instant::now())
    }

    /// [`Self::claim`] against an explicit clock, for tests.
    pub fn claim_at(&self, signature: [u8; SIGNATURE_LEN], now: Instant) -> bool {
        if let Some(mut entry) = self.seen.get_mut(&signature) {
            let expired = now.saturating_duration_since(entry.seen) > self.ttl;
            if expired {
                *entry = Entry {
                    seen: now,
                    stage: Stage::Claimed,
                };
                return true;
            }
            if entry.stage == Stage::Claimed {
                return false;
            }
            *entry = Entry {
                seen: now,
                stage: Stage::Claimed,
            };
            return true;
        }
        self.insert(signature, now, Stage::Claimed);
        true
    }

    /// Hand a claimed signature back: the copy it was claimed for was refused,
    /// so a later delivery of the same target transaction may try again.
    ///
    /// The signature stays remembered as an attempt — it is the claim that is
    /// undone, not the sighting. Answers `false` for a signature that was never
    /// claimed, or that is no longer remembered.
    pub fn release(&self, signature: [u8; SIGNATURE_LEN]) -> bool {
        match self.seen.get_mut(&signature) {
            Some(mut entry) if entry.stage == Stage::Claimed => {
                entry.stage = Stage::Attempted;
                true
            }
            _ => false,
        }
    }

    /// The stage the signature is in, if it is still remembered.
    pub fn stage(&self, signature: [u8; SIGNATURE_LEN]) -> Option<Stage> {
        self.seen
            .get(&signature)
            .filter(|entry| !self.is_expired(entry, Instant::now()))
            .map(|entry| entry.stage)
    }

    /// Whether the signature is currently claimed.
    pub fn is_claimed(&self, signature: [u8; SIGNATURE_LEN]) -> bool {
        self.stage(signature) == Some(Stage::Claimed)
    }

    fn is_expired(&self, entry: &Entry, now: Instant) -> bool {
        now.saturating_duration_since(entry.seen) > self.ttl
    }

    fn insert(&self, signature: [u8; SIGNATURE_LEN], now: Instant, stage: Stage) {
        self.seen.insert(signature, Entry { seen: now, stage });
        self.prune(now);
    }

    /// Drop expired entries, then the oldest ones until the table is back under
    /// its capacity. Cheap enough to run on the insert path: an expired sweep is
    /// a linear scan of a table that is bounded anyway.
    fn prune(&self, now: Instant) {
        if self.seen.len() <= self.capacity {
            self.seen
                .retain(|_, entry| now.saturating_duration_since(entry.seen) <= self.ttl);
            return;
        }

        let mut timestamps: Vec<Instant> =
            self.seen.iter().map(|entry| entry.value().seen).collect();
        timestamps.sort_unstable();
        let excess = self.seen.len().saturating_sub(self.capacity);
        if let Some(cutoff) = timestamps.get(excess).copied() {
            self.seen.retain(|_, entry| entry.seen > cutoff);
        }
    }

    /// Number of signatures currently tracked.
    pub fn len(&self) -> usize {
        self.seen.len()
    }

    /// Whether nothing is tracked.
    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }

    /// The configured TTL.
    pub fn ttl(&self) -> Duration {
        self.ttl
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signature(seed: u8) -> [u8; SIGNATURE_LEN] {
        [seed; SIGNATURE_LEN]
    }

    #[test]
    fn the_first_claim_wins_and_a_repeat_is_rejected() {
        let dedupe = SignatureDedupe::new(Duration::from_secs(60), 128);
        assert!(dedupe.claim(signature(1)));
        assert!(!dedupe.claim(signature(1)));
        assert!(dedupe.claim(signature(2)));
    }

    #[test]
    fn an_unparsed_attempt_does_not_block_the_later_claim() {
        // The preconfirmation frame of a router swap: seen, but undecodable.
        let dedupe = SignatureDedupe::new(Duration::from_secs(120), 128);
        let start = Instant::now();
        assert!(dedupe.record_attempt_at(signature(7), start));
        assert_eq!(dedupe.stage(signature(7)), Some(Stage::Attempted));

        // The LaserStream delivery for the same signature carries `meta` and
        // yields an intent, so it must still be claimable.
        assert!(dedupe.claim_at(signature(7), start + Duration::from_millis(300)));
        assert_eq!(dedupe.stage(signature(7)), Some(Stage::Claimed));

        // A second stream repeating the same trade afterwards is refused.
        assert!(!dedupe.claim_at(signature(7), start + Duration::from_millis(310)));
    }

    #[test]
    fn a_repeated_attempt_stays_an_attempt() {
        let dedupe = SignatureDedupe::new(Duration::from_secs(60), 128);
        let start = Instant::now();
        assert!(dedupe.record_attempt_at(signature(3), start));
        assert!(!dedupe.record_attempt_at(signature(3), start + Duration::from_secs(1)));
        assert_eq!(dedupe.stage(signature(3)), Some(Stage::Attempted));
        assert!(dedupe.claim_at(signature(3), start + Duration::from_secs(2)));
    }

    #[test]
    fn a_claim_after_the_ttl_counts_as_new() {
        let dedupe = SignatureDedupe::new(Duration::from_secs(5), 128);
        let start = Instant::now();
        assert!(dedupe.claim_at(signature(1), start));
        assert!(!dedupe.claim_at(signature(1), start + Duration::from_secs(4)));
        assert!(dedupe.claim_at(signature(1), start + Duration::from_secs(6)));
    }

    #[test]
    fn a_repeat_does_not_extend_the_ttl() {
        let dedupe = SignatureDedupe::new(Duration::from_secs(5), 128);
        let start = Instant::now();
        assert!(dedupe.record_attempt_at(signature(1), start));
        // Repeated re-delivery inside the window changes nothing…
        assert!(!dedupe.record_attempt_at(signature(1), start + Duration::from_secs(4)));
        // …so the signature is forgotten five seconds after the FIRST sighting
        // and may then be claimed as a new trade.
        assert!(dedupe.claim_at(signature(1), start + Duration::from_secs(6)));
    }

    #[test]
    fn expired_entries_are_swept_on_insert() {
        let dedupe = SignatureDedupe::new(Duration::from_secs(1), 128);
        let start = Instant::now();
        assert!(dedupe.record_attempt_at(signature(1), start));
        assert!(dedupe.record_attempt_at(signature(2), start + Duration::from_secs(2)));
        assert_eq!(dedupe.len(), 1, "the expired entry is gone");
    }

    #[test]
    fn the_table_never_exceeds_its_capacity() {
        let dedupe = SignatureDedupe::new(Duration::from_secs(600), 8);
        let start = Instant::now();
        for i in 0..64u8 {
            dedupe.record_attempt_at(signature(i), start + Duration::from_millis(u64::from(i)));
        }
        assert!(dedupe.len() <= 8, "len is {}", dedupe.len());
    }

    #[test]
    fn a_refused_copy_hands_its_claim_back_to_the_next_delivery() {
        // A preconfirmation of a swap whose pool is still cold: claimed, then
        // refused. The LaserStream delivery must get its own turn.
        let dedupe = SignatureDedupe::new(Duration::from_secs(60), 128);
        assert!(dedupe.claim(signature(9)));
        assert!(dedupe.release(signature(9)));
        assert_eq!(dedupe.stage(signature(9)), Some(Stage::Attempted));
        assert!(
            dedupe.claim(signature(9)),
            "the later delivery is claimable"
        );
        assert!(!dedupe.claim(signature(9)), "and only once");

        // A signature that was merely seen, or never seen, has no claim to lose.
        dedupe.record_attempt(signature(10));
        assert!(!dedupe.release(signature(10)));
        assert_eq!(dedupe.stage(signature(10)), Some(Stage::Attempted));
        assert!(!dedupe.release(signature(11)));
    }

    #[test]
    fn distinct_signatures_do_not_interfere() {
        let dedupe = SignatureDedupe::new(Duration::from_secs(60), 4);
        for i in 0..4u8 {
            assert!(dedupe.claim(signature(i)));
        }
        for i in 0..4u8 {
            assert!(!dedupe.claim(signature(i)));
        }
    }
}
