// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! What happens after the POST.
//!
//! The consumer never waits for its own transaction: a landing that takes three
//! hundred milliseconds must not hold the path that could copy the next signal.
//! This module runs behind it and answers three questions the fast path cannot:
//!
//! 1. Did the copy land, and in which slot?
//! 2. Did the target it was mirrored from land?
//! 3. If the target failed after the copy was already bought, does the position
//!    have to be sold back?
//!
//! Everything here may await; nothing here is on the hot path.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::watch;

use crate::chains::solana::solana_sdk::pubkey::Pubkey;
use crate::chains::solana::solana_sdk::signature::Signer;
use crate::logger::{self, LogTag};

use super::consumer::{log_outcome, rollback_decision, CopyEngine, CopyOutcome, RollbackDecision};
use super::ledger::LiveCopy;
use super::stream::{CopySignal, SignalSource};

/// How the reconciliation is tuned.
#[derive(Debug, Clone)]
pub struct ReconcileConfig {
    /// How long to poll for the copy's own landing.
    pub landing_timeout: Duration,
    /// How long the target must confirm before it counts as missing.
    pub target_timeout: Duration,
    /// How often to poll the status endpoints.
    pub poll_interval: Duration,
}

impl Default for ReconcileConfig {
    fn default() -> Self {
        Self {
            landing_timeout: Duration::from_secs(12),
            target_timeout: Duration::from_secs(6),
            poll_interval: Duration::from_millis(400),
        }
    }
}

/// A landed position, handed to whoever keeps the durable book.
#[derive(Debug, Clone)]
pub struct LandedPosition {
    /// The task that opened it.
    pub task_id: i64,
    /// The token held.
    pub mint: Pubkey,
    /// The copy's signature.
    pub signature: String,
    /// The token amount involved.
    pub amount: u64,
    /// Measured latency for the trade, once the landing slot is known.
    pub slot_delta: Option<i64>,
}

/// Where a landed position goes after the landing tracker resolves it.
///
/// The Helius fast path deliberately does not write SQLite: the hot path may not
/// wait on a transaction. Whoever owns the durable book implements this and the
/// tracker calls it on its own task.
pub trait LandedPositionSink: Send + Sync {
    /// Record a position that landed.
    fn record(&self, position: LandedPosition);
}

/// What following a submitted copy to its landing ends in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Settlement {
    /// The chain did not answer in time. Whether the copy landed stays unknown,
    /// and the copy ledger keeps its record as submitted.
    Unconfirmed,
    /// The copy landed, this many slots after the target's own transaction when
    /// both slots are known.
    Landed(Option<i64>),
    /// The chain rejected the copy. The string is what it answered.
    Failed(String),
}

/// The landing/rollback tracker.
pub struct Reconciler {
    engine: Arc<CopyEngine>,
    client: reqwest::Client,
    rpc_url: String,
    config: ReconcileConfig,
    sink: Option<Arc<dyn LandedPositionSink>>,
}

impl Reconciler {
    /// Build a tracker over a running engine.
    pub fn new(
        engine: Arc<CopyEngine>,
        rpc_url: String,
        config: ReconcileConfig,
        sink: Option<Arc<dyn LandedPositionSink>>,
    ) -> Arc<Self> {
        let client = crate::net::client_builder()
            .tcp_nodelay(true)
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Arc::new(Self {
            engine,
            client,
            rpc_url,
            config,
            sink,
        })
    }

    /// Follow one copy to its landing, then decide whether it must be undone.
    ///
    /// `live` is the copy's record for the copy ledger, when it has one: it is
    /// stored as submitted by the caller, and settled here with the chain's
    /// answer.
    pub fn spawn(
        self: &Arc<Self>,
        signal: &CopySignal,
        outcome: &CopyOutcome,
        live: Option<LiveCopy>,
        shutdown: watch::Receiver<bool>,
    ) {
        let (signature, mint, task_id, amount, rolling) = match outcome {
            CopyOutcome::Submitted {
                task_id,
                signature,
                mint,
                side,
                amount,
                ..
            } => (
                signature.clone(),
                *mint,
                Some(*task_id),
                *amount,
                matches!(side, super::decoder::Side::Buy),
            ),
            _ => return,
        };
        if !rolling {
            return;
        }

        let tracker = Arc::clone(self);
        let target = signal.signature.to_vec();
        let source = signal.source;
        let signal_slot = signal.slot;
        let expected_mint = mint;
        let signature_clone = signature.clone();
        tokio::spawn(async move {
            let settlement = tracker
                .track(
                    signature_clone,
                    expected_mint,
                    task_id,
                    amount,
                    target,
                    source,
                    signal_slot,
                    shutdown,
                )
                .await;
            // The copy ledger settles the row it stored for the submission.
            if let Some(record) = live.and_then(|copy| copy.settled(&settlement)) {
                super::service::record_live(record);
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    async fn track(
        &self,
        signature: String,
        mint: Pubkey,
        task_id: Option<i64>,
        amount: u64,
        target: Vec<u8>,
        source: SignalSource,
        signal_slot: Option<u64>,
        mut shutdown: watch::Receiver<bool>,
    ) -> Settlement {
        let Some(status) = super::consumer::await_landing(
            &self.client,
            &self.rpc_url,
            &signature,
            self.config.landing_timeout,
            self.config.poll_interval,
            &mut shutdown,
        )
        .await
        else {
            logger::warning(
                LogTag::Trader,
                &format!("helius_copy landing_unconfirmed tx={signature}"),
            );
            // Whether the copy landed stays unknown, so it cannot be booked:
            // the place it held in the positions book is given back. The
            // wallet-history sync books the tokens if they arrived.
            if let Some(task_id) = task_id {
                self.engine.unconfirmed(task_id, &mint, &signature);
            }
            return Settlement::Unconfirmed;
        };

        if status.ends_with(":failed") {
            logger::warning(
                LogTag::Trader,
                &format!("helius_copy landing_failed tx={signature}"),
            );
            // The copy bought nothing, so nothing of it may be sold afterwards:
            // not by a fast target sell, not by a rollback.
            if let Some(task_id) = task_id {
                self.engine.abandon(task_id, &mint, &signature);
            }
            return Settlement::Failed(status);
        }

        // The copy is in. Hold it at what it really received, not at what the
        // route promised at worst: the SQLite book learns of the position
        // seconds later, and an exit inside that window sells this amount.
        let fill = self.landed_fill(&signature, &mint).await;
        let received = fill.received.unwrap_or(amount);
        let slot_delta = match (fill.slot, signal_slot) {
            (Some(ours), Some(theirs)) => Some(ours as i64 - theirs as i64),
            _ => None,
        };
        if let Some(task_id) = task_id {
            self.engine.landed(task_id, &mint, &signature, received);
        }

        logger::info(
            LogTag::Trader,
            &format!("helius_copy landed tx={signature} slot_delta={slot_delta:?} status={status}"),
        );

        // The copy is in. The only remaining question is whether the trade it was
        // mirrored from also made it; a target that failed means the copy bought
        // something the target never actually bought.
        let mut rolled_back = false;
        if let Some(target_signature) = task_id.and_then(|_| bs58_signature(&target)) {
            let target_status = super::consumer::await_landing(
                &self.client,
                &self.rpc_url,
                &target_signature,
                self.config.target_timeout,
                self.config.poll_interval,
                &mut shutdown,
            )
            .await;

            let (failed, confirmed) = match target_status {
                Some(status) if status.ends_with(":failed") => (true, true),
                Some(_) => (false, true),
                None => (false, false),
            };

            let decision = rollback_decision(
                source,
                self.engine.settings.auto_exit_on_target_fail,
                failed,
                confirmed,
            );
            if decision == RollbackDecision::Exit {
                rolled_back = true;
                logger::warning(
                    LogTag::Trader,
                    &format!(
                        "helius_copy rollback target_failed={failed} confirmed={confirmed} tx={signature}"
                    ),
                );
                let task = task_id.and_then(|id| {
                    self.engine
                        .tasks
                        .snapshot()
                        .iter()
                        .find(|task| task.id == id)
                        .cloned()
                });
                if let Some(task) = task {
                    let outcome = self.engine.force_exit(&task, mint).await;
                    log_outcome("rollback", &outcome);
                    // The exit is a live copy of its own, and the ledger is told of
                    // it as of any other.
                    if let Some(copy) = LiveCopy::submitted(&outcome) {
                        super::service::record_live(copy.record().clone());
                    }
                }
            }
        }

        // A copy that stays is a position, and is handed to whoever keeps the
        // durable book. One that is sold back is not.
        if !rolled_back {
            if let Some(sink) = &self.sink {
                sink.record(LandedPosition {
                    task_id: task_id.unwrap_or_default(),
                    mint,
                    signature: signature.clone(),
                    amount: received,
                    slot_delta,
                });
            }
        }
        Settlement::Landed(slot_delta)
    }

    /// What the landed copy `signature` shows: the slot it landed in and how
    /// much of `mint` it moved to our wallet.
    ///
    /// One `getTransaction` read answers both. The token balances of our own
    /// transaction are the only source of the amount an exit must sell: a quote
    /// is a floor, and the copy may have filled better than that.
    async fn landed_fill(&self, signature: &str, mint: &Pubkey) -> LandedFill {
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "getTransaction",
            "params": [
                signature,
                { "encoding": "jsonParsed", "maxSupportedTransactionVersion": 0, "commitment": "confirmed" },
            ],
        });
        let Ok(result) = super::caches::rpc_call(&self.client, &self.rpc_url, body).await else {
            return LandedFill::default();
        };
        LandedFill {
            slot: result.get("slot").and_then(serde_json::Value::as_u64),
            received: super::stream::meta_from_notification(&result).and_then(|meta| {
                super::overlay::received_from_meta(&meta, &self.engine.payer.pubkey(), mint)
            }),
        }
    }
}

/// What a landed copy-buy shows about itself.
#[derive(Debug, Default)]
struct LandedFill {
    /// The slot the copy landed in.
    slot: Option<u64>,
    /// The base units of the mint our wallet received; `None` when the
    /// transaction does not show it.
    received: Option<u64>,
}

fn bs58_signature(bytes: &[u8]) -> Option<String> {
    let signature: [u8; 64] = bytes.try_into().ok()?;
    Some(crate::chains::solana::solana_sdk::signature::Signature::from(signature).to_string())
}

/// The age of a signature lookup, so a tracker can report why it gave up.
pub fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    #[test]
    fn the_default_timeouts_fit_a_slot_time_budget() {
        let config = ReconcileConfig::default();
        assert!(config.poll_interval < config.target_timeout);
        assert!(config.target_timeout < config.landing_timeout);
    }

    #[test]
    fn a_rollback_fires_only_for_speculative_sources() {
        assert_eq!(
            rollback_decision(SignalSource::PreconfBam, true, true, true),
            RollbackDecision::Exit
        );
        assert_eq!(
            rollback_decision(SignalSource::LaserStream, true, true, true),
            RollbackDecision::Keep
        );
    }

    #[test]
    fn a_signature_round_trips_through_base58() {
        let bytes = [9u8; 64];
        let rendered = bs58_signature(&bytes).expect("64 bytes");
        let parsed = crate::chains::solana::solana_sdk::signature::Signature::from_str(&rendered)
            .expect("valid signature");
        assert_eq!(parsed.as_ref(), &bytes);
    }

    #[test]
    fn a_short_signature_is_rejected() {
        assert!(bs58_signature(&[1u8; 10]).is_none());
    }

    // ---------------------------------------------------- the landing tracker
    //
    // A copy-buy is made with the engine's own rig and then followed to its
    // landing over a JSON-RPC endpoint on this machine.

    use crate::chains::solana::solana_sdk::signature::Signer;
    use crate::helius::consumer::tests::{owning_rig, reported, Options, Rig, SLOT, TASK};
    use crate::helius::decoder::Side;
    use crate::helius::stream::{TokenBalance, TxMeta};
    use crate::helius::test_support::{rpc, Asked};
    use serde_json::{json, Value};

    /// A signature status the way the chain reports it: `confirmationStatus`
    /// names the level it reached, `err` is present when it failed.
    fn status(failed: bool) -> Value {
        json!({
            "confirmationStatus": "confirmed",
            "slot": SLOT + 1,
            "err": if failed { json!({ "InstructionError": [0, "Custom"] }) } else { Value::Null },
        })
    }

    /// What the chain says about one copy and its target: either may have failed
    /// on chain, and `received` is what the copy's own transaction shows our
    /// wallet holding of the mint afterwards.
    #[derive(Clone, Copy)]
    struct Landing {
        copy_failed: bool,
        target_failed: bool,
        received: Option<u64>,
    }

    /// Both the copy and its target landed; the copy's fill is not readable.
    const LANDED: Landing = Landing {
        copy_failed: false,
        target_failed: false,
        received: None,
    };

    /// The chain's answer to one request about the copy `signature` and its
    /// target.
    fn answer_chain(
        method: &str,
        params: &Value,
        payer: Pubkey,
        mint: Pubkey,
        signature: &str,
        landing: Landing,
    ) -> Value {
        match method {
            "getSignatureStatuses" => {
                let asked = params[0][0].as_str().unwrap_or_default();
                let failed = if asked == signature {
                    landing.copy_failed
                } else {
                    landing.target_failed
                };
                json!({ "context": { "slot": SLOT + 1 }, "value": [status(failed)] })
            }
            "getTransaction" => json!({
                "slot": SLOT + 1,
                "meta": {
                    "err": null,
                    "preTokenBalances": [],
                    // The RPC names an address in base58; the SDK's own serde
                    // writes a `Pubkey` as raw bytes.
                    "postTokenBalances": landing
                        .received
                        .map(|amount| {
                            json!([{
                                "mint": mint.to_string(),
                                "owner": payer.to_string(),
                                "uiTokenAmount": { "amount": amount.to_string(), "decimals": 6 },
                            }])
                        })
                        .unwrap_or(Value::Null),
                },
            }),
            _ => Value::Null,
        }
    }

    /// A copy-buy whose target swap is known only from its token balances, so the
    /// copy is routed and holds the route's minimum until it lands.
    async fn routed_buy(rig: &Rig) -> (CopySignal, String) {
        rig.routes.promising(900_000);
        let signal = CopySignal {
            source: SignalSource::PreconfHelius,
            slot: Some(SLOT),
            tx_index: Some(0),
            signature: [6; 64],
            wire: Vec::new(),
            received_at: Instant::now(),
            status: None,
            meta: Some(TxMeta {
                err: None,
                pre_token_balances: Vec::new(),
                post_token_balances: vec![TokenBalance {
                    mint: rig.mint.to_string(),
                    owner: Some(rig.wallet.pubkey().to_string()),
                    amount: 5_000_000,
                }],
            }),
        };
        let outcome = rig.engine.handle(signal.clone()).await;
        let signature = reported(&outcome).signature;
        assert_eq!(
            rig.engine
                .positions
                .get(TASK, &rig.mint)
                .map(|held| held.amount),
            Some(900_000),
            "until the landing is read back the copy holds what the route promised at worst"
        );
        (signal, signature)
    }

    /// Make a routed copy-buy and follow it to its landing on a chain that
    /// answers as `landing`, the way the service does, handing kept copies to
    /// `sink`.
    async fn follow_into(
        rig: &Rig,
        landing: Landing,
        sink: Option<Arc<dyn LandedPositionSink>>,
    ) -> (Asked, Settlement) {
        let (signal, signature) = routed_buy(rig).await;
        let payer = rig.engine.payer.pubkey();
        let mint = rig.mint;
        let copied = signature.clone();
        let script = move |method: &str, params: &Value| {
            answer_chain(method, params, payer, mint, &copied, landing)
        };
        let (url, asked) = rpc(script).await;
        let tracker = Reconciler::new(
            Arc::clone(&rig.engine),
            url,
            ReconcileConfig {
                poll_interval: Duration::from_millis(5),
                ..ReconcileConfig::default()
            },
            sink,
        );
        let (_shutdown, shutdown) = watch::channel(false);
        let settlement = tracker
            .track(
                signature,
                rig.mint,
                Some(TASK),
                900_000,
                signal.signature.to_vec(),
                signal.source,
                signal.slot,
                shutdown,
            )
            .await;
        (asked, settlement)
    }

    /// Make a routed copy-buy and follow it to its landing on a chain that
    /// answers as `landing`, the way the service does.
    async fn follow(rig: &Rig, landing: Landing) -> (Asked, Settlement) {
        follow_into(rig, landing, None).await
    }

    /// Where the tracker hands a landed copy: what the positions book is told.
    #[derive(Default)]
    struct Recorder(std::sync::Mutex<Vec<LandedPosition>>);

    impl LandedPositionSink for Recorder {
        fn record(&self, position: LandedPosition) {
            self.0.lock().expect("the recorded landings").push(position);
        }
    }

    /// What was handed to the book.
    fn recorded(sink: &Recorder) -> Vec<LandedPosition> {
        sink.0.lock().expect("the recorded landings").clone()
    }

    /// Whether the book holds `mint` open, or is opening it.
    async fn holds(mint: &Pubkey) -> bool {
        crate::positions::state::holds_open_round(&mint.to_string()).await
    }

    #[tokio::test]
    async fn a_status_is_read_as_the_chain_reports_it() {
        let (url, _) = rpc(|method, _| match method {
            "getSignatureStatuses" => {
                json!({ "context": { "slot": 9 }, "value": [status(false)] })
            }
            _ => Value::Null,
        })
        .await;

        let status =
            super::super::consumer::signature_status(&reqwest::Client::new(), &url, "sig").await;

        assert_eq!(status, Ok(Some("confirmed".to_owned())));
    }

    /// The brief's case (b): the target fails after our copy landed, and the
    /// copy filled better than the route promised. The rollback sells every
    /// token the copy received, not the minimum the route quoted.
    #[tokio::test]
    async fn a_rollback_sells_what_the_copy_received_not_what_the_route_promised() {
        let rig = Rig::new(Options::default());
        follow(
            &rig,
            Landing {
                target_failed: true,
                received: Some(1_234_567),
                ..LANDED
            },
        )
        .await;

        let sold = rig
            .routes()
            .pop()
            .expect("the failed target rolls the copy back");
        assert_eq!((sold.side, sold.amount), (Side::Sell, 1_234_567));
        assert!(
            rig.engine.positions.get(TASK, &rig.mint).is_none(),
            "the rolled-back position is gone"
        );
        assert!(rig.recent.get(TASK, &rig.mint).is_none());
        assert_eq!(
            rig.routes().len(),
            2,
            "the copy was bought once and sold once"
        );
    }

    /// A copy that lands while its target lands too keeps its position, held at
    /// what it received: an exit in the following minute sells that amount.
    #[tokio::test]
    async fn a_landed_copy_is_held_at_what_it_received() {
        let rig = Rig::new(Options::default());
        let (asked, settlement) = follow(
            &rig,
            Landing {
                received: Some(1_234_567),
                ..LANDED
            },
        )
        .await;

        // The chain put the copy one slot after the target's own transaction,
        // and the ledger is told just that.
        assert_eq!(settlement, Settlement::Landed(Some(1)));
        assert_eq!(
            rig.routes().len(),
            1,
            "a landed target leaves the copy alone"
        );
        let held = rig
            .recent
            .get(TASK, &rig.mint)
            .expect("the landing reaches the overlay");
        assert_eq!(held.amount, 1_234_567);
        assert_eq!(
            rig.engine.held(TASK, &rig.mint).map(|held| held.amount),
            Some(1_234_567)
        );
        assert!(
            asked
                .lock()
                .expect("the asked requests")
                .iter()
                .any(|request| { request["method"] == "getTransaction" }),
            "the fill is read from the landed transaction"
        );
    }

    /// A copy that failed on chain bought nothing: nothing of it may be sold
    /// afterwards.
    #[tokio::test]
    async fn a_copy_that_failed_on_chain_leaves_nothing_to_sell() {
        let rig = Rig::new(Options::default());
        let (_, settlement) = follow(
            &rig,
            Landing {
                copy_failed: true,
                ..LANDED
            },
        )
        .await;

        // The chain's own answer is what the ledger is told.
        assert_eq!(settlement, Settlement::Failed("confirmed:failed".to_owned()));
        assert!(rig.engine.positions.get(TASK, &rig.mint).is_none());
        assert!(rig.recent.get(TASK, &rig.mint).is_none());
        assert_eq!(
            rig.routes().len(),
            1,
            "nothing is sold for a copy that never bought"
        );
    }

    /// A copy the RPC never reports may still land: nothing is confirmed or
    /// failed, and the ledger is told to leave the copy as submitted.
    #[tokio::test]
    async fn a_copy_the_chain_never_answers_for_leaves_its_landing_unknown() {
        let rig = Rig::new(Options::default());
        let (signal, signature) = routed_buy(&rig).await;
        let (url, _) = rpc(|_, _| Value::Null).await;
        let tracker = Reconciler::new(
            Arc::clone(&rig.engine),
            url,
            ReconcileConfig {
                landing_timeout: Duration::from_millis(40),
                poll_interval: Duration::from_millis(5),
                ..ReconcileConfig::default()
            },
            None,
        );
        let (_shutdown, shutdown) = watch::channel(false);

        let settlement = tracker
            .track(
                signature,
                rig.mint,
                Some(TASK),
                900_000,
                signal.signature.to_vec(),
                signal.source,
                signal.slot,
                shutdown,
            )
            .await;

        assert_eq!(settlement, Settlement::Unconfirmed);
    }

    /// When the landed transaction shows no token balance for our wallet, the
    /// amount the route promised at worst is what the position holds.
    #[tokio::test]
    async fn a_copy_without_a_readable_fill_keeps_the_promised_amount() {
        let rig = Rig::new(Options::default());
        follow(&rig, LANDED).await;

        let held = rig
            .recent
            .get(TASK, &rig.mint)
            .expect("the landing reaches the overlay");
        assert_eq!(held.amount, 900_000);
    }

    // ------------------------------------------------------ the book sink
    //
    // A copy the tracker keeps is a position: it is handed to the positions
    // book. A copy that is sold back, or that failed, is not.

    #[tokio::test]
    async fn a_kept_copy_is_handed_to_the_book() {
        let rig = Rig::new(Options::default());
        let sink = Arc::new(Recorder::default());

        let (_, settlement) = follow_into(
            &rig,
            Landing {
                received: Some(1_234_567),
                ..LANDED
            },
            Some(sink.clone()),
        )
        .await;

        assert_eq!(settlement, Settlement::Landed(Some(1)));
        let handed = recorded(&sink);
        assert_eq!(handed.len(), 1);
        let copy_signature = rig
            .engine
            .positions
            .get(TASK, &rig.mint)
            .expect("the copy is held")
            .signature;
        assert_eq!(
            (
                handed[0].task_id,
                handed[0].mint,
                handed[0].signature.as_str(),
                handed[0].amount,
                handed[0].slot_delta
            ),
            (TASK, rig.mint, copy_signature.as_str(), 1_234_567, Some(1))
        );
    }

    #[tokio::test]
    async fn a_rolled_back_copy_is_not_handed_to_the_book() {
        let rig = Rig::new(Options::default());
        let sink = Arc::new(Recorder::default());

        follow_into(
            &rig,
            Landing {
                target_failed: true,
                received: Some(1_234_567),
                ..LANDED
            },
            Some(sink.clone()),
        )
        .await;

        assert!(
            recorded(&sink).is_empty(),
            "a copy that is sold back is not a position"
        );
    }

    #[tokio::test]
    async fn a_rollback_of_a_task_that_owns_its_exits_gives_the_mints_place_back() {
        let (_directory, rig) = owning_rig(2).await;
        let sink = Arc::new(Recorder::default());

        follow_into(
            &rig,
            Landing {
                target_failed: true,
                received: Some(1_234_567),
                ..LANDED
            },
            Some(sink.clone()),
        )
        .await;

        assert!(!holds(&rig.mint).await, "the place is given back");
        assert!(recorded(&sink).is_empty());
    }

    #[tokio::test]
    async fn a_copy_the_chain_never_answers_for_gives_its_place_in_the_book_back() {
        let (_directory, rig) = owning_rig(2).await;
        let (signal, signature) = routed_buy(&rig).await;
        let (url, _) = rpc(|_, _| Value::Null).await;
        let sink = Arc::new(Recorder::default());
        let tracker = Reconciler::new(
            Arc::clone(&rig.engine),
            url,
            ReconcileConfig {
                landing_timeout: Duration::from_millis(40),
                poll_interval: Duration::from_millis(5),
                ..ReconcileConfig::default()
            },
            Some(sink.clone()),
        );
        let (_shutdown, shutdown) = watch::channel(false);

        let settlement = tracker
            .track(
                signature,
                rig.mint,
                Some(TASK),
                900_000,
                signal.signature.to_vec(),
                signal.source,
                signal.slot,
                shutdown,
            )
            .await;

        assert_eq!(settlement, Settlement::Unconfirmed);
        assert!(!holds(&rig.mint).await, "the place is given back");
        assert!(recorded(&sink).is_empty());
        assert!(
            rig.engine.held(TASK, &rig.mint).is_some(),
            "the engine still holds what it sent: whether it landed is unknown"
        );
    }
}
