// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! The shared claim table: one target transaction, one copy per task.
//!
//! The legacy wallet watcher and the Helius fast path both see the same target
//! transaction, the watcher a moment after the streams do. A signature table
//! local to either path cannot stop the other path from buying again, so the
//! decision to execute lives here, where both paths ask before they execute.
//!
//! A claim is taken as `Pending` and then either completed or released. A path
//! that finds a pending claim waits for it instead of racing it: a claim whose
//! holder never reports back expires, so a crashed holder cannot block the
//! fallback for longer than [`PENDING_TTL`].

use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use dashmap::DashMap;

/// How long a claim stays with the path that took it when that path reports
/// neither a completion nor a release.
pub const PENDING_TTL: Duration = Duration::from_secs(5);

/// How long a completed copy keeps refusing a second one for the same target
/// transaction. The wallet watcher delivers a transaction again on a reconnect
/// or a poll, so a copy has to stay refused for longer than a slot.
pub const COMPLETE_TTL: Duration = Duration::from_secs(10 * 60);

/// Expired entries are swept on every nth claim, so the table never grows with
/// the trading history of the process.
const SWEEP_EVERY: u64 = 512;

/// What a claim's holder has done with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimState {
    /// A path is executing the copy.
    Pending,
    /// A path executed the copy; the target transaction must not be copied again.
    Complete,
}

/// The answer to "may this path copy the target transaction?"
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Claim {
    /// This path took the claim and owes a [`ClaimRegistry::complete`] or a
    /// [`ClaimRegistry::release`].
    Acquired,
    /// Another path holds the claim. Wait for it; do not execute.
    PendingElsewhere,
    /// Another path already copied the transaction.
    Complete,
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    state: ClaimState,
    since: Instant,
}

/// The process-wide claim table, keyed by task and target signature.
///
/// Live trades of different tasks for the same wallet are different decisions,
/// so the task is part of the key: when two tasks follow one wallet, each still
/// gets its own copy, and each still gets it only once.
#[derive(Debug, Default)]
pub struct ClaimRegistry {
    entries: DashMap<(i64, [u8; 64]), Entry>,
}

impl ClaimRegistry {
    /// An empty table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask to copy the target transaction `signature` for task `task_id`.
    pub fn claim(&self, task_id: i64, signature: [u8; 64]) -> Claim {
        self.sweep();
        let key = (task_id, signature);
        match self.entries.entry(key) {
            dashmap::mapref::entry::Entry::Occupied(mut entry) => {
                match entry.get().state {
                    ClaimState::Complete if entry.get().since.elapsed() < COMPLETE_TTL => {
                        return Claim::Complete;
                    }
                    ClaimState::Pending if entry.get().since.elapsed() < PENDING_TTL => {
                        return Claim::PendingElsewhere;
                    }
                    // Expired either way: the holder is gone or the copy is
                    // long past, so the transaction is this caller's again.
                    _ => {}
                }
                entry.insert(Entry {
                    state: ClaimState::Pending,
                    since: Instant::now(),
                });
                Claim::Acquired
            }
            dashmap::mapref::entry::Entry::Vacant(entry) => {
                entry.insert(Entry {
                    state: ClaimState::Pending,
                    since: Instant::now(),
                });
                Claim::Acquired
            }
        }
    }

    /// Report that the copy this path took the claim for was executed.
    pub fn complete(&self, task_id: i64, signature: [u8; 64]) {
        self.entries.insert(
            (task_id, signature),
            Entry {
                state: ClaimState::Complete,
                since: Instant::now(),
            },
        );
    }

    /// Hand the claim back: this path did not copy the transaction, so another
    /// path may. A claim another path holds is left alone.
    pub fn release(&self, task_id: i64, signature: [u8; 64]) {
        self.entries.remove_if(&(task_id, signature), |_, entry| {
            entry.state == ClaimState::Pending
        });
    }

    /// What the table knows about the transaction, or `None` when nothing does.
    pub fn state(&self, task_id: i64, signature: [u8; 64]) -> Option<ClaimState> {
        match self.entries.get(&(task_id, signature)) {
            Some(entry) => {
                let ttl = match entry.state {
                    ClaimState::Pending => PENDING_TTL,
                    ClaimState::Complete => COMPLETE_TTL,
                };
                (entry.since.elapsed() < ttl).then_some(entry.state)
            }
            None => None,
        }
    }

    /// Whether another path already copied the transaction.
    pub fn is_complete(&self, task_id: i64, signature: [u8; 64]) -> bool {
        self.state(task_id, signature) == Some(ClaimState::Complete)
    }

    /// How many entries the table holds, expired ones included until the next
    /// sweep.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether nothing was ever claimed.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Drop the expired entries, now.
    pub fn prune(&self) -> usize {
        let before = self.entries.len();
        self.entries.retain(|_, entry| {
            let ttl = match entry.state {
                ClaimState::Pending => PENDING_TTL,
                ClaimState::Complete => COMPLETE_TTL,
            };
            entry.since.elapsed() < ttl
        });
        before - self.entries.len()
    }

    /// Forget everything. Used by tests that share the process-wide table.
    pub fn clear(&self) {
        self.entries.clear();
    }

    /// The table every copy path of this process shares.
    ///
    /// It is handed out as a shared handle rather than a static reference, so a
    /// path can be given a private table in a test without the static getting
    /// in the way.
    pub fn shared() -> Arc<Self> {
        static SHARED: LazyLock<Arc<ClaimRegistry>> =
            LazyLock::new(|| Arc::new(ClaimRegistry::new()));
        Arc::clone(&SHARED)
    }

    fn sweep(&self) {
        static CLAIMS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if CLAIMS
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .is_multiple_of(SWEEP_EVERY)
        {
            self.prune();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signature(byte: u8) -> [u8; 64] {
        [byte; 64]
    }

    #[test]
    fn a_target_transaction_is_claimed_by_one_path_at_a_time() {
        let claims = ClaimRegistry::new();
        assert_eq!(claims.claim(1, signature(1)), Claim::Acquired);
        assert_eq!(
            claims.claim(1, signature(1)),
            Claim::PendingElsewhere,
            "a second path must wait instead of copying again"
        );
        assert_eq!(
            claims.claim(2, signature(1)),
            Claim::Acquired,
            "a second task following the same wallet makes its own copy"
        );
    }

    #[test]
    fn a_released_claim_is_free_again() {
        let claims = ClaimRegistry::new();
        assert_eq!(claims.claim(1, signature(2)), Claim::Acquired);
        claims.release(1, signature(2));
        assert_eq!(claims.state(1, signature(2)), None);
        assert_eq!(claims.claim(1, signature(2)), Claim::Acquired);
    }

    #[test]
    fn a_completed_copy_refuses_every_later_delivery() {
        let claims = ClaimRegistry::new();
        assert_eq!(claims.claim(1, signature(3)), Claim::Acquired);
        claims.complete(1, signature(3));
        assert!(claims.is_complete(1, signature(3)));
        assert_eq!(claims.claim(1, signature(3)), Claim::Complete);
        assert_eq!(
            claims.claim(1, signature(4)),
            Claim::Acquired,
            "another transaction of the same task is a new copy"
        );
    }

    #[test]
    fn a_release_does_not_undo_a_completed_copy() {
        let claims = ClaimRegistry::new();
        claims.claim(1, signature(5));
        claims.complete(1, signature(5));
        // A late failure report from the same path must not reopen the copy.
        claims.release(1, signature(5));
        assert!(claims.is_complete(1, signature(5)));
    }

    #[test]
    fn expired_entries_are_pruned_and_their_transaction_is_free_again() {
        let claims = ClaimRegistry::new();
        claims.claim(1, signature(6));
        claims.complete(2, signature(7));
        // Age both entries past their time to live.
        claims.entries.insert(
            (1, signature(6)),
            Entry {
                state: ClaimState::Pending,
                since: Instant::now() - PENDING_TTL - Duration::from_secs(1),
            },
        );
        claims.entries.insert(
            (2, signature(7)),
            Entry {
                state: ClaimState::Complete,
                since: Instant::now() - COMPLETE_TTL - Duration::from_secs(1),
            },
        );
        assert_eq!(claims.state(1, signature(6)), None);
        assert_eq!(claims.state(2, signature(7)), None);
        assert_eq!(claims.prune(), 2);
        assert!(claims.is_empty());
        assert_eq!(claims.claim(1, signature(6)), Claim::Acquired);
    }

    #[test]
    fn every_copy_path_sees_one_table() {
        let (first, second) = (ClaimRegistry::shared(), ClaimRegistry::shared());
        assert!(Arc::ptr_eq(&first, &second));
    }
}
