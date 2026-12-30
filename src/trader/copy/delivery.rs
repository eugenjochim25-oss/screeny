// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! The gate every copy path passes before it executes a target transaction.
//!
//! The wallet watcher and the Helius fast path both deliver the same target
//! swap: the streams first, the watcher a moment later. Muting one of them
//! would work only while the other is up — a stream that is down, or a swap it
//! cannot decode, must still be copied by the watcher. So neither is muted.
//! Both ask the same table ([`ClaimRegistry`]), and the table lets exactly one
//! of them copy a transaction for a given task.
//!
//! Three cases tell a delivery what to do:
//!
//! * **Copied already.** The other path executed the copy. The delivery stands
//!   back; there is nothing left to buy, and nothing of the position to sell.
//! * **Being copied.** The other path holds the claim. The delivery waits a
//!   bounded time for the answer: a copy that completes means stand back, a
//!   claim that is handed back means the copy was refused and this path may
//!   take it. A claim still held after the wait is left to its holder.
//! * **Free.** The delivery takes the claim and owes an answer: it reports the
//!   copy as executed, or hands the claim back. A delivery that returns early
//!   without an answer — an error, a closed store — hands back every claim it
//!   still owes when it is dropped.

use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::chains::solana::solana_sdk::signature::Signature;
use crate::helius::claims::{Claim, ClaimRegistry, ClaimState};

use super::CopyTask;

/// How long a delivery waits for a copy another path is executing right now.
///
/// The fast path holds its claim for the build and the POST: a few hundred
/// milliseconds for a native copy, up to its route budget for a routed one.
/// The wait covers the native case; a delivery that finds the claim still held
/// afterwards stands back and leaves the copy to the path that holds it.
pub const PENDING_WAIT: Duration = Duration::from_millis(1_500);

/// How often a waiting delivery looks at the table.
const PENDING_POLL: Duration = Duration::from_millis(10);

/// The target signature as the key the claim table is keyed by.
///
/// `None` for a string that is not a signature: an activity without one cannot
/// be claimed, and the caller treats it as it did before the gate existed.
pub fn signature_bytes(signature: &str) -> Option<[u8; 64]> {
    Signature::from_str(signature)
        .ok()
        .and_then(|signature| signature.as_ref().try_into().ok())
}

/// The claims one delivery took, and still owes an answer to.
///
/// While it lives, the tasks it holds are refused to every other copy path. It
/// is settled one task at a time as the delivery executes or refuses each copy;
/// whatever is still owed is handed back when the delivery ends.
pub struct DeliveryClaims {
    registry: Arc<ClaimRegistry>,
    owed: Vec<(i64, [u8; 64])>,
}

impl DeliveryClaims {
    /// A delivery that owes nothing, for an activity that cannot be claimed.
    pub fn vacant(registry: &Arc<ClaimRegistry>) -> Self {
        Self {
            registry: Arc::clone(registry),
            owed: Vec::new(),
        }
    }

    fn forget(&mut self, task_id: i64, signature: [u8; 64]) {
        self.owed.retain(|(owed_task, owed_signature)| {
            *owed_task != task_id || *owed_signature != signature
        });
    }

    /// Report that the copy of task `task_id` was executed.
    pub fn settle(&mut self, task_id: i64, signature: [u8; 64]) {
        self.registry.complete(task_id, signature);
        self.forget(task_id, signature);
    }

    /// Report that this path did not copy the transaction for task `task_id`.
    pub fn release(&mut self, task_id: i64, signature: [u8; 64]) {
        self.registry.release(task_id, signature);
        self.forget(task_id, signature);
    }

    /// How many claims the delivery still owes an answer to.
    pub fn owed(&self) -> usize {
        self.owed.len()
    }
}

impl Drop for DeliveryClaims {
    fn drop(&mut self) {
        for (task_id, signature) in self.owed.drain(..) {
            self.registry.release(task_id, signature);
        }
    }
}

/// Ask whether `tasks` may copy the target transaction `signature`.
///
/// Returns the claims the delivery now owes an answer to, and the tasks that
/// were admitted. A task that is not admitted was copied already, or is being
/// copied, by another path.
pub async fn admit(
    registry: &Arc<ClaimRegistry>,
    signature: [u8; 64],
    tasks: Vec<CopyTask>,
) -> (DeliveryClaims, Vec<CopyTask>) {
    admit_with_wait(registry, signature, tasks, PENDING_WAIT).await
}

/// [`admit`] with an explicit wait for a claim another path holds.
pub(super) async fn admit_with_wait(
    registry: &Arc<ClaimRegistry>,
    signature: [u8; 64],
    tasks: Vec<CopyTask>,
    wait: Duration,
) -> (DeliveryClaims, Vec<CopyTask>) {
    let mut claims = DeliveryClaims::vacant(registry);
    let mut admitted = Vec::with_capacity(tasks.len());
    for task in tasks {
        let claim = match registry.claim(task.id, signature) {
            Claim::PendingElsewhere => await_holder(registry, task.id, signature, wait).await,
            claim => claim,
        };
        match claim {
            Claim::Acquired => {
                claims.owed.push((task.id, signature));
                admitted.push(task);
            }
            // Copied already, or still being copied: either way not this
            // delivery's to execute.
            Claim::Complete | Claim::PendingElsewhere => {}
        }
    }
    (claims, admitted)
}

/// Wait for the path that holds the claim, and ask again once it has answered.
async fn await_holder(
    registry: &ClaimRegistry,
    task_id: i64,
    signature: [u8; 64],
    wait: Duration,
) -> Claim {
    let deadline = Instant::now() + wait;
    loop {
        tokio::time::sleep(PENDING_POLL).await;
        match registry.state(task_id, signature) {
            Some(ClaimState::Pending) if Instant::now() < deadline => continue,
            Some(ClaimState::Pending) => return Claim::PendingElsewhere,
            Some(ClaimState::Complete) => return Claim::Complete,
            // Released or expired: the transaction is this caller's to ask for.
            None => return registry.claim(task_id, signature),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chains::ChainId;
    use crate::trader::copy::{ExitMode, SizingMode};
    use crate::trader::paper::TradingMode;

    fn task(id: i64) -> CopyTask {
        CopyTask {
            id,
            chain: ChainId::Solana,
            target_address: "target-wallet".to_owned(),
            label: None,
            enabled: true,
            mode: TradingMode::Live,
            sizing: SizingMode::Fixed { sol: 0.1 },
            exit_mode: ExitMode::Mirror,
            exit_policy_overrides: Default::default(),
            max_native_per_trade: 0.1,
            max_native_per_token: 0.1,
            total_budget_native: 1.0,
            min_target_trade_native: None,
            max_target_trade_native: None,
            buy_once_per_token: false,
            slippage_pct: 1.0,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            require_filter_pass: None,
            copy_stable_quoted: None,
            pause_reason: None,
            paused_at: None,
            paper_started_at: None,
        }
    }

    fn signature(byte: u8) -> [u8; 64] {
        [byte; 64]
    }

    #[test]
    fn a_signature_is_parsed_into_the_key_the_table_is_keyed_by() {
        let rendered = Signature::from(signature(9)).to_string();
        assert_eq!(signature_bytes(&rendered), Some(signature(9)));
        assert!(signature_bytes("not-a-signature").is_none());
    }

    #[tokio::test]
    async fn the_watcher_stands_back_when_the_fast_path_copied_the_swap() {
        let registry = Arc::new(ClaimRegistry::new());
        // The fast path: claim, build, send, report.
        assert_eq!(registry.claim(1, signature(1)), Claim::Acquired);
        registry.complete(1, signature(1));

        // The watcher delivers the same swap a moment later.
        let (claims, admitted) = admit(&registry, signature(1), vec![task(1)]).await;
        assert!(admitted.is_empty(), "a copied swap is not copied twice");
        assert_eq!(claims.owed(), 0);
        drop(claims);
        assert!(registry.is_complete(1, signature(1)));
    }

    #[tokio::test]
    async fn the_watcher_waits_for_a_copy_in_flight() {
        let registry = Arc::new(ClaimRegistry::new());
        assert_eq!(registry.claim(1, signature(2)), Claim::Acquired);

        // The fast path finishes its copy while the watcher waits.
        let holder = {
            let registry = Arc::clone(&registry);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(40)).await;
                registry.complete(1, signature(2));
            })
        };
        let started = Instant::now();
        let (_claims, admitted) = admit_with_wait(
            &registry,
            signature(2),
            vec![task(1)],
            Duration::from_secs(5),
        )
        .await;
        assert!(started.elapsed() >= Duration::from_millis(40));
        assert!(
            admitted.is_empty(),
            "the copy that completed is not made again"
        );
        holder.await.unwrap();
    }

    #[tokio::test]
    async fn a_refused_fast_copy_leaves_the_swap_to_the_watcher() {
        let registry = Arc::new(ClaimRegistry::new());
        assert_eq!(registry.claim(1, signature(3)), Claim::Acquired);
        // The fast path could not build the copy and hands the swap back.
        registry.release(1, signature(3));

        let (mut claims, admitted) = admit(&registry, signature(3), vec![task(1)]).await;
        assert_eq!(admitted.iter().map(|task| task.id).collect::<Vec<_>>(), [1]);
        assert_eq!(claims.owed(), 1);
        assert_eq!(registry.state(1, signature(3)), Some(ClaimState::Pending));

        // The watcher executed the copy: the swap is copied, for good.
        claims.settle(1, signature(3));
        assert_eq!(claims.owed(), 0);
        assert!(registry.is_complete(1, signature(3)));
    }

    #[tokio::test]
    async fn a_delivery_that_ends_without_an_answer_hands_its_claims_back() {
        let registry = Arc::new(ClaimRegistry::new());
        let (mut claims, admitted) = admit(&registry, signature(4), vec![task(1), task(2)]).await;
        assert_eq!(
            admitted.len(),
            2,
            "two tasks following one wallet each copy it"
        );
        assert_eq!(registry.state(2, signature(4)), Some(ClaimState::Pending));

        // The delivery fails between its two copies: the first was executed, the
        // second never reached. The second claim must not stay taken.
        claims.settle(1, signature(4));
        drop(claims);
        assert!(registry.is_complete(1, signature(4)));
        assert_eq!(
            registry.state(2, signature(4)),
            None,
            "an unexecuted copy is free again"
        );
        assert_eq!(registry.claim(2, signature(4)), Claim::Acquired);
    }

    #[tokio::test]
    async fn a_claim_nobody_answers_is_left_to_its_holder() {
        let registry = Arc::new(ClaimRegistry::new());
        assert_eq!(registry.claim(1, signature(5)), Claim::Acquired);
        let (claims, admitted) = admit_with_wait(
            &registry,
            signature(5),
            vec![task(1)],
            Duration::from_millis(60),
        )
        .await;
        assert!(admitted.is_empty());
        assert_eq!(registry.state(1, signature(5)), Some(ClaimState::Pending));
        drop(claims);
        assert_eq!(registry.state(1, signature(5)), Some(ClaimState::Pending));
    }
}
