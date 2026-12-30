// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! What the copy ledger is told about a live copy the fast path submitted.
//!
//! The hot path sends a copy before it stores anything and never waits for a
//! database. A submitted copy therefore leaves this module as a ledger record
//! that the service writes off the hot path, and that settles later with the
//! chain's answer: the same row goes from submitted to confirmed or failed,
//! and the copy's spend is booked once, when its submission is stored.

use chrono::{Duration as ChronoDuration, Utc};

use super::consumer::{CopyOutcome, LAMPORTS_PER_SOL};
use super::decoder::Side;
use super::reconcile::Settlement;
use super::telemetry::LatencySample;

/// The copy ledger's own outcome, which shares its name with the fast path's.
use crate::trader::copy::CopyOutcome as LedgerOutcome;
use crate::trader::copy::{CopySellDecision, CopyTelemetry, LiveDecision};

/// A live copy the fast path submitted, as the copy ledger shows it.
#[derive(Debug, Clone)]
pub struct LiveCopy {
    /// The copy's submission, as the ledger stores it.
    submitted: LedgerOutcome,
}

impl LiveCopy {
    /// The ledger record of a submitted live copy.
    ///
    /// `None` for a paper copy, which the paper pipeline records, and for a
    /// refusal, which is stored nowhere: the fast path released its claim, and
    /// the wallet watcher may still copy the same swap.
    pub fn submitted(outcome: &CopyOutcome) -> Option<Self> {
        let CopyOutcome::Submitted {
            task_id,
            signature,
            mint,
            latency,
            side,
            mirrored,
            ..
        } = outcome
        else {
            return None;
        };
        let telemetry = Self::telemetry(latency);
        // A copy that mirrors a trade is recorded against that trade, with the
        // trade's own figures. A rollback mirrors nothing: it is recorded
        // against the exit's own transaction, with no trade to show.
        let (target_sol, target_tokens) = mirrored
            .target
            .map_or((0.0, 0.0), |trade| (trade.sol, trade.tokens));
        let submitted = match side {
            Side::Buy => LedgerOutcome::LiveSubmitted(LiveDecision {
                task_id: *task_id,
                target_address: mirrored.wallet.to_string(),
                target_signature: latency.signature.clone(),
                mint: mint.to_string(),
                target_size_sol: target_sol,
                target_token_amount: target_tokens,
                // What the task's sizing asked for and the copy spent.
                sized_sol: mirrored.spent as f64 / LAMPORTS_PER_SOL,
                transaction_signature: Some(signature.clone()),
                error: None,
                telemetry,
            }),
            Side::Sell => LedgerOutcome::LiveSellSubmitted(CopySellDecision {
                task_id: *task_id,
                target_address: mirrored.wallet.to_string(),
                target_signature: latency.signature.clone(),
                mint: mint.to_string(),
                target_token_amount: target_tokens,
                target_sol_amount: target_sol,
                // A fast-path exit sells everything the task holds.
                exit_percentage: None,
                transaction_signature: Some(signature.clone()),
                error: None,
                telemetry,
                paper_fill: None,
                exit_rule: None,
                take_profit_level: None,
                paper_context: None,
            }),
        };
        Some(Self { submitted })
    }

    /// The submission, as the ledger stores it.
    pub fn record(&self) -> &LedgerOutcome {
        &self.submitted
    }

    /// The record the chain's answer leaves the copy with, when the answer
    /// settles it.
    ///
    /// A copy that landed is the same copy, confirmed, and one the chain
    /// rejected is the same copy, failed: either settles the row the submission
    /// stored instead of adding a row, so the copy's spend is booked once. A
    /// copy the chain did not answer for stays as submitted, and so does an
    /// exit: the chain's answer to a sell is not read back.
    pub fn settled(&self, answer: &Settlement) -> Option<LedgerOutcome> {
        let LedgerOutcome::LiveSubmitted(submitted) = &self.submitted else {
            return None;
        };
        let mut decision = submitted.clone();
        match answer {
            Settlement::Landed(slots) => {
                decision.telemetry.confirmed_at = Some(Utc::now());
                decision.telemetry.landed_slot_delta = *slots;
                Some(LedgerOutcome::LiveConfirmed(decision))
            }
            Settlement::Failed(status) => {
                decision.error = Some(format!("the copy failed on chain ({status})"));
                Some(LedgerOutcome::LiveFailed(decision))
            }
            // Whether the copy landed is still unknown; its row says no more
            // than that it was submitted.
            Settlement::Unconfirmed => None,
        }
    }

    /// The copy's timeline and arrival distance, as the ledger shows them.
    ///
    /// The hot path stamps nothing and only times itself, so its durations
    /// place the copy's steps in time, the last of them being the moment the
    /// Sender answered.
    fn telemetry(latency: &LatencySample) -> CopyTelemetry {
        let submitted_at = Utc::now();
        let decided_at = submitted_at - ChronoDuration::milliseconds(latency.sender_rtt_ms as i64);
        let decoded_at = decided_at - ChronoDuration::microseconds(latency.build_sign_us as i64);
        let detected_at = decoded_at - ChronoDuration::microseconds(latency.decode_us as i64);
        CopyTelemetry {
            // A preconfirmation belongs to no block yet, and a fast copy is
            // read from a stream rather than a block: there is no block time to
            // measure the arrival from.
            target_block_time: None,
            detected_at,
            decoded_at,
            decided_at,
            submitted_at: Some(submitted_at),
            confirmed_at: None,
            // The fast path routes a copy without quoting the target's trade.
            target_price_sol: None,
            fill_price_sol: None,
            backfill: false,
            slot_delta: latency.slot_delta,
            source: Some(latency.source.to_owned()),
            landed_slot_delta: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chains::solana::solana_sdk::pubkey::Pubkey;
    use crate::chains::solana::solana_sdk::signature::Signature;
    use crate::helius::consumer::{MirroredTrade, PaperCopy, SkipReason, TargetTrade};
    use crate::helius::decoder::DexKind;

    const TASK: i64 = 7;

    fn wallet() -> Pubkey {
        Pubkey::new_from_array([2; 32])
    }

    fn mint() -> Pubkey {
        Pubkey::new_from_array([1; 32])
    }

    /// The copy's own transaction.
    const OWN: &str = "copy-signature";
    /// The transaction of the trade the copy mirrors.
    const TARGET: &str = "target-signature";

    /// A buy of 1.25 SOL for 800,000 tokens, as a copy mirrors it.
    fn bought() -> TargetTrade {
        TargetTrade {
            sol: 1.25,
            tokens: 800_000.0,
        }
    }

    /// What the fast path reports for a submitted copy that mirrors `trade` and
    /// spent `spent` lamports.
    fn submitted(side: Side, trade: Option<TargetTrade>, source: &'static str, spent: u64) -> CopyOutcome {
        CopyOutcome::Submitted {
            task_id: TASK,
            signature: OWN.to_owned(),
            mint: mint(),
            side,
            amount: 1_000_000,
            latency: LatencySample {
                source,
                signature: TARGET.to_owned(),
                slot: Some(42),
                decode_us: 1_500,
                build_sign_us: 2_000,
                sender_rtt_ms: 40,
                slot_delta: Some(3),
                processing_ms: 45,
                ms_since_bank_created: Some(600),
            },
            mirrored: MirroredTrade {
                wallet: wallet(),
                target: trade,
                spent,
            },
            cold_pool_fetch_ms: None,
        }
    }

    /// A buy of the target's trade on which the task spent 0.05 SOL.
    fn buy() -> CopyOutcome {
        submitted(Side::Buy, Some(bought()), "preconf_helius", 50_000_000)
    }

    /// A copy, as the fast path submitted it.
    fn live(outcome: &CopyOutcome) -> LiveCopy {
        LiveCopy::submitted(outcome).expect("a submitted copy has a ledger record")
    }

    fn submission(outcome: &CopyOutcome) -> LedgerOutcome {
        live(outcome).record().clone()
    }

    fn live_submitted(outcome: &CopyOutcome) -> LiveDecision {
        let LedgerOutcome::LiveSubmitted(decision) = submission(outcome) else {
            panic!("a submitted buy is a live submission")
        };
        decision
    }

    #[test]
    fn a_submitted_buy_is_recorded_as_a_live_copy_of_the_target_s_trade() {
        let decision = live_submitted(&buy());
        assert_eq!(decision.task_id, TASK);
        assert_eq!(decision.target_address, wallet().to_string());
        assert_eq!(decision.target_signature, TARGET);
        assert_eq!(decision.mint, mint().to_string());
        assert_eq!(
            (decision.target_size_sol, decision.target_token_amount),
            (1.25, 800_000.0)
        );
        // What the task's sizing asked for, which is what the ledger books.
        assert_eq!(decision.sized_sol, 0.05);
        assert_eq!(decision.transaction_signature.as_deref(), Some(OWN));
        assert_eq!(decision.error, None);
    }

    #[test]
    fn a_copy_is_recorded_with_the_stream_and_the_arrival_distance_it_was_copied_at() {
        let telemetry = live_submitted(&buy()).telemetry;
        assert_eq!(telemetry.source.as_deref(), Some("preconf_helius"));
        assert_eq!(telemetry.slot_delta, Some(3));
        assert_eq!(telemetry.landed_slot_delta, None, "nothing has landed yet");
        assert_eq!(telemetry.confirmed_at, None);
        // A preconfirmation belongs to no block yet, so there is no block to
        // measure the copy's arrival from.
        assert_eq!(telemetry.target_block_time, None);
        assert!(!telemetry.backfill);
        assert_eq!(
            telemetry.target_price_sol,
            None,
            "the fast path quotes no target price"
        );
    }

    #[test]
    fn a_copy_s_timeline_runs_back_from_the_sender_s_answer() {
        // The hot path stamps nothing; it only times itself. Its durations
        // place the copy's decisions in time, the last of them being the
        // moment the Sender answered.
        let telemetry = live_submitted(&buy()).telemetry;
        let submitted_at = telemetry.submitted_at.expect("the copy was submitted");
        assert!(
            Utc::now().signed_duration_since(submitted_at) < ChronoDuration::seconds(5),
            "the copy is recorded as submitted moments ago"
        );
        assert_eq!(
            submitted_at.signed_duration_since(telemetry.decided_at),
            ChronoDuration::milliseconds(40),
            "the Sender took 40 ms to answer"
        );
        assert_eq!(
            telemetry.decided_at.signed_duration_since(telemetry.decoded_at),
            ChronoDuration::microseconds(2_000),
            "building and signing took 2 ms"
        );
        assert_eq!(
            telemetry.decoded_at.signed_duration_since(telemetry.detected_at),
            ChronoDuration::microseconds(1_500),
            "decoding took 1.5 ms"
        );
    }

    #[test]
    fn a_buy_whose_trade_is_unknown_is_recorded_with_no_trade_of_the_target() {
        let decision = live_submitted(&submitted(Side::Buy, None, "preprocessed", 50_000_000));
        assert_eq!((decision.target_size_sol, decision.target_token_amount), (0.0, 0.0));
        assert_eq!(
            decision.sized_sol, 0.05,
            "the copy itself is sized by the task"
        );
    }

    #[test]
    fn a_submitted_sell_is_recorded_as_a_live_sell() {
        let sold = TargetTrade {
            sol: 0.8,
            tokens: 900_000.0,
        };
        let outcome = submitted(Side::Sell, Some(sold), "preprocessed", 0);
        let LedgerOutcome::LiveSellSubmitted(decision) = submission(&outcome) else {
            panic!("a submitted sell is a live sell")
        };
        assert_eq!(decision.task_id, TASK);
        assert_eq!(decision.target_address, wallet().to_string());
        assert_eq!(decision.target_signature, TARGET);
        assert_eq!(decision.mint, mint().to_string());
        assert_eq!(
            (decision.target_sol_amount, decision.target_token_amount),
            (0.8, 900_000.0)
        );
        assert_eq!(decision.exit_percentage, None, "the copy sold all it held");
        assert_eq!(decision.transaction_signature.as_deref(), Some(OWN));
        assert_eq!(decision.telemetry.source.as_deref(), Some("preprocessed"));
        assert_eq!(decision.telemetry.slot_delta, Some(3));
    }

    #[test]
    fn a_rollback_is_recorded_against_the_exit_s_own_transaction() {
        // Nothing on the target side asked for a rollback, so there is no
        // target transaction to name: the row belongs to the exit itself.
        let own = Signature::from([7u8; 64]).to_string();
        let latency = LatencySample {
            source: "rollback",
            signature: own.clone(),
            slot: None,
            slot_delta: None,
            ..LatencySample::default()
        };
        let outcome = CopyOutcome::Submitted {
            task_id: TASK,
            signature: own.clone(),
            mint: mint(),
            side: Side::Sell,
            amount: 1_000_000,
            latency,
            mirrored: MirroredTrade {
                wallet: wallet(),
                target: None,
                spent: 0,
            },
            cold_pool_fetch_ms: None,
        };
        let LedgerOutcome::LiveSellSubmitted(decision) = submission(&outcome) else {
            panic!("a rollback is a live sell")
        };
        assert_eq!(decision.target_signature, own);
        assert_eq!(decision.transaction_signature.as_deref(), Some(own.as_str()));
        assert_eq!(
            (decision.target_sol_amount, decision.target_token_amount),
            (0.0, 0.0)
        );
        assert_eq!(decision.telemetry.source.as_deref(), Some("rollback"));
        assert_eq!(decision.telemetry.slot_delta, None);
    }

    #[test]
    fn a_landed_buy_is_the_same_copy_confirmed_with_its_landing_distance() {
        let copy = live(&buy());
        let LedgerOutcome::LiveConfirmed(decision) = copy
            .settled(&Settlement::Landed(Some(1)))
            .expect("a landed buy is confirmed")
        else {
            panic!("a landed buy is confirmed")
        };
        // The same decision under the same key: the ledger settles its row
        // instead of adding one, and books nothing again.
        assert_eq!(decision.target_signature, TARGET);
        assert_eq!(decision.transaction_signature.as_deref(), Some(OWN));
        assert_eq!(decision.sized_sol, 0.05);
        assert_eq!(decision.target_size_sol, 1.25);
        assert!(decision.telemetry.confirmed_at.is_some());
        assert_eq!(decision.telemetry.landed_slot_delta, Some(1));
        assert_eq!(
            decision.telemetry.slot_delta,
            Some(3),
            "the distance the copy was read at stays on the record"
        );
        assert_eq!(decision.telemetry.source.as_deref(), Some("preconf_helius"));
        assert_eq!(decision.error, None);
    }

    #[test]
    fn a_buy_that_lands_in_the_target_s_slot_is_confirmed_at_zero() {
        // Same slot: the copy landed no slot after the target.
        let LedgerOutcome::LiveConfirmed(decision) = live(&buy())
            .settled(&Settlement::Landed(Some(0)))
            .expect("a landed buy is confirmed")
        else {
            panic!("a landed buy is confirmed")
        };
        assert_eq!(decision.telemetry.landed_slot_delta, Some(0));
    }

    #[test]
    fn a_buy_whose_landing_slot_is_unknown_is_confirmed_without_a_landing_distance() {
        let LedgerOutcome::LiveConfirmed(decision) = live(&buy())
            .settled(&Settlement::Landed(None))
            .expect("a landed buy is confirmed")
        else {
            panic!("a landed buy is confirmed")
        };
        assert!(decision.telemetry.confirmed_at.is_some());
        assert_eq!(decision.telemetry.landed_slot_delta, None);
    }

    #[test]
    fn a_buy_the_chain_rejects_is_the_same_copy_failed() {
        let copy = live(&buy());
        let LedgerOutcome::LiveFailed(decision) = copy
            .settled(&Settlement::Failed("confirmed:failed".to_owned()))
            .expect("a rejected buy is a failure")
        else {
            panic!("a rejected buy is a failure")
        };
        assert_eq!(decision.target_signature, TARGET);
        assert_eq!(decision.transaction_signature.as_deref(), Some(OWN));
        assert_eq!(decision.sized_sol, 0.05);
        assert!(
            decision
                .error
                .as_deref()
                .is_some_and(|error| error.contains("confirmed:failed")),
            "the chain's answer is what the ledger shows: {:?}",
            decision.error
        );
        assert_eq!(decision.telemetry.confirmed_at, None);
        assert_eq!(decision.telemetry.landed_slot_delta, None);
    }

    #[test]
    fn a_buy_the_chain_did_not_answer_for_stays_as_submitted() {
        // A transaction the RPC has not seen may still land: nothing of it is
        // confirmed or failed, and nothing is booked again.
        assert!(live(&buy()).settled(&Settlement::Unconfirmed).is_none());
    }

    #[test]
    fn the_chain_s_answer_to_an_exit_settles_nothing() {
        // A sell is sent and not read back: its record says it was submitted.
        let exit = live(&submitted(Side::Sell, Some(bought()), "laserstream_ws", 0));
        assert!(exit.settled(&Settlement::Landed(Some(1))).is_none());
        assert!(exit.settled(&Settlement::Failed("confirmed:failed".to_owned())).is_none());
        assert!(exit.settled(&Settlement::Unconfirmed).is_none());
    }

    #[test]
    fn a_paper_copy_or_a_refusal_is_not_a_ledger_record() {
        // A paper copy is the paper pipeline's to record, and a refusal is
        // stored nowhere: the wallet watcher may still copy the same swap.
        assert!(LiveCopy::submitted(&CopyOutcome::Skipped(SkipReason::NothingToSell)).is_none());

        let paper = CopyOutcome::Paper(PaperCopy {
            task_id: TASK,
            wallet: wallet(),
            target_signature: TARGET.to_owned(),
            slot: 42,
            mint: mint(),
            dex: DexKind::PumpFunLegacy,
            side: Side::Buy,
            target_sol: 1.25,
            target_tokens: 800_000.0,
            latency: LatencySample::default(),
        });
        assert!(LiveCopy::submitted(&paper).is_none());
    }
}
