// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! The Helius ultra-low-latency copy-trading stack.
//!
//! # Shape
//!
//! ```text
//! stream.rs    preconf + preprocessed + LaserStream race -> CopySignal
//! frame.rs     binary frame + wire version decoding (legacy / v0 / v1)
//! v1.rs        the SIMD-0385 transaction-v1 reader the locked SDK lacks
//! decoder.rs   CopySignal -> CopySwapIntent (native swap + meta fallback)
//! dedupe.rs    two-stage claim: an unparsed attempt never blocks a parse
//! consumer.rs  task match, kill switch, quote, build, sign, Sender POST
//! ledger.rs    the copy ledger's record of a live copy, written off the hot
//!              path and settled when the chain answers
//! claims.rs    one claim per task and target signature, shared with the
//!              wallet-watcher path so a swap is copied exactly once
//! overlay.rs   landed copy-buys of the last minute, for exits that must not
//!              wait for the position book
//! router.rs    the router fallback for a swap no native venue builder knows
//! caches.rs    blockhash and priority fee, refreshed off the hot path
//! sender.rs    Helius Sender submission, tips and regional endpoints
//! telemetry.rs per-trade latency and the slot-aware kill switch
//! pure_mode.rs which screener pollers pure copy mode pauses
//! ```
//!
//! # The hot path
//!
//! A copy trade must not perform a single synchronous RPC call between "frame
//! arrived" and "POST sent". Everything it needs is already in memory:
//!
//! ```text
//! frame -> decode (frame.rs) -> dedupe (dedupe.rs) -> parse target's swap
//!       -> build + sign against the cached blockhash (caches.rs)
//!       -> POST to Sender (sender.rs) -> telemetry (telemetry.rs)
//! ```
//!
//! Only the last step touches the network, and nothing awaits the database, the
//! dashboard or the P&L writer.

pub mod caches;
pub mod claims;
pub mod consumer;
pub mod decoder;
pub mod dedupe;
pub mod frame;
pub mod ledger;
pub mod multihop;
pub mod overlay;
pub mod pure_mode;
pub mod reconcile;
pub mod router;
pub mod sender;
pub mod service;
pub mod stream;
pub mod telemetry;
pub mod v1;

#[cfg(test)]
pub(crate) mod test_support;

use std::sync::Arc;
use std::time::Duration;

use crate::chains::solana::solana_sdk::{
    hash::Hash,
    instruction::Instruction,
    signature::{Keypair, Signer},
    transaction::{Transaction, VersionedTransaction},
};

pub use caches::{BlockhashCache, PriorityFeeCache};
pub use claims::{Claim, ClaimRegistry, ClaimState};
pub use consumer::{
    log_outcome, rollback_decision, CopyEngine, CopyOutcome, EngineSettings, Held, MarketCache,
    OpenPosition, OpenPositions, PaperCopy, RollbackDecision, SkipReason, TaskRegistry,
    TaskSnapshot,
};
pub use decoder::{CopySwapIntent, DecodeOutcome, DexKind, Side, TargetDecoder};
pub use dedupe::{SignatureDedupe, Stage};
pub use frame::{
    DetectedFrame, FrameError, PreconfFrame, PreconfStatus, PreprocessedFrame, SlotFrame,
    SlotStatus, WireKind, PRECONF_HEADER_LEN, PREPROCESSED_PREFIX_LEN,
};
pub use overlay::{received_from_meta, RecentBuy, RecentBuys, RECENT_TTL};
pub use router::{RouteBuilder, RouteRequest, Routed, SwapRouters, ROUTE_BUDGET_MS};
pub use sender::{
    HeliusSenderClient, SenderConfig, SenderError, SenderRegion, DEFAULT_TIP_LAMPORTS,
    MIN_TIP_LAMPORTS,
};
pub use stream::{CopySignal, Ingest, IngestConfig, SignalSource};
pub use telemetry::{
    KillSwitchVerdict, LatencyKillSwitch, LatencyRecorder, LatencySample, LiveSlotState,
};

/// A running Helius stack: the three-stream race plus the caches and Sender
/// client the hot path reads.
pub struct HeliusRuntime {
    /// The always-current blockhash.
    pub blockhash: Arc<BlockhashCache>,
    /// The always-current priority fee estimate.
    pub priority_fee: Arc<PriorityFeeCache>,
    /// The Sender submission client.
    pub sender: HeliusSenderClient,
    /// The running stream race, when wallets were configured.
    pub ingest: Option<Ingest>,
    /// The signature table the streams and the consumer share.
    pub dedupe: Arc<SignatureDedupe>,
    /// The live slot clock: fed by the streams, read by the kill switch and by
    /// the Sender rebroadcasts. One per runtime, so every stream of the stack
    /// and the consumer agree on the slot the chain is in.
    pub live_slots: Arc<LiveSlotState>,
    /// The authenticated Helius RPC endpoint the caches read.
    pub rpc_url: String,
    /// The HTTP client of the stack's off-hot-path reads: the lookup tables a
    /// router-built copy names.
    pub client: reqwest::Client,
}

impl HeliusRuntime {
    /// Start the background caches and the stream race.
    ///
    /// The caches are started even when the stream race is not, because a copy
    /// that arrives over any other path still needs them. `rpc_url` must be the
    /// authenticated Helius HTTP endpoint.
    pub fn start(
        sender_config: SenderConfig,
        ingest_config: IngestConfig,
        rpc_url: String,
        blockhash_poll: Duration,
        priority_fee_poll: Duration,
        priority_level: String,
        shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> Result<Self, String> {
        sender_config
            .validate()
            .map_err(|error| error.to_string())?;

        let http = crate::net::client_builder()
            .tcp_nodelay(true)
            .pool_idle_timeout(Duration::from_secs(90))
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| format!("cannot build the cache HTTP client: {e}"))?;

        let blockhash = BlockhashCache::new();
        let priority_fee = PriorityFeeCache::new(sender_config.compute_unit_price);

        {
            let cache = Arc::clone(&blockhash);
            let client = http.clone();
            let url = rpc_url.clone();
            let mut shutdown = shutdown.clone();
            tokio::spawn(async move {
                cache
                    .run(client, url, blockhash_poll, shutdown.clone())
                    .await;
                let _ = shutdown.changed().await;
            });
        }
        {
            let cache = Arc::clone(&priority_fee);
            let client = http.clone();
            let url = rpc_url.clone();
            let mut shutdown = shutdown.clone();
            tokio::spawn(async move {
                cache
                    .run(
                        client,
                        url,
                        priority_level,
                        Vec::new(),
                        priority_fee_poll,
                        shutdown.clone(),
                    )
                    .await;
                let _ = shutdown.changed().await;
            });
        }

        let sender = HeliusSenderClient::new(sender_config).map_err(|e| e.to_string())?;

        let dedupe = Arc::new(SignatureDedupe::new(
            ingest_config.dedupe_ttl,
            ingest_config.dedupe_capacity,
        ));
        let live_slots = Arc::new(LiveSlotState::new());
        // The streams record into the runtime's own table, so the consumer that
        // claims from `runtime.dedupe` sees every frame the streams have seen.
        let ingest = if ingest_config.wallets.is_empty() {
            None
        } else {
            Some(stream::spawn_with_dedupe(
                ingest_config,
                Arc::clone(&live_slots),
                Arc::clone(&dedupe),
            )?)
        };

        Ok(Self {
            blockhash,
            priority_fee,
            sender,
            ingest,
            dedupe,
            live_slots,
            rpc_url,
            client: http,
        })
    }

    /// Detach the running stream race, so a consumer can own its receiver.
    pub fn take_ingest(&mut self) -> Option<Ingest> {
        self.ingest.take()
    }

    /// Start the stream race for `config`'s wallets over this runtime's slot
    /// clock and signature table.
    ///
    /// The supervisor calls it for every change of the wallet set. A race
    /// started here records into the same table the consumer claims from, so a
    /// signature an earlier race saw still refuses a second copy.
    pub fn subscribe(&self, config: IngestConfig) -> Result<Ingest, String> {
        stream::spawn_with_dedupe(
            config,
            Arc::clone(&self.live_slots),
            Arc::clone(&self.dedupe),
        )
    }

    /// Build and sign one copy transaction: the tip to Sender leads, the
    /// copied swap instructions follow.
    ///
    /// The swap instructions carry the compute budget they were built for, the
    /// venue's unit limit and the cached fee. The Sender's own budget is left
    /// out on purpose: put in front, its limit and price would be the first on
    /// the chain and win over the venue's.
    pub fn build_copy(
        &self,
        payer: &Keypair,
        swap_instructions: &[Instruction],
        blockhash: Hash,
    ) -> Result<VersionedTransaction, SenderError> {
        // The swap leads with the copy's own compute budget, and on-chain only the
        // first limit and the first price count: the budget is kept in front and
        // the tip follows it, so nothing that costs compute runs before the
        // budget is set.
        let budget = swap_instructions
            .iter()
            .take_while(|instruction| {
                instruction.program_id
                    == crate::chains::solana::solana_compute_budget_interface::id()
            })
            .count();
        let mut instructions = Vec::with_capacity(swap_instructions.len() + 1);
        instructions.extend_from_slice(&swap_instructions[..budget]);
        instructions.push(self.sender.tip_instruction(&payer.pubkey())?);
        instructions.extend_from_slice(&swap_instructions[budget..]);
        Ok(VersionedTransaction::from(
            Transaction::new_signed_with_payer(
                &instructions,
                Some(&payer.pubkey()),
                &[payer],
                blockhash,
            ),
        ))
    }

    /// A runtime without background work, for tests that only need the
    /// signature table and the Sender builder.
    #[cfg(test)]
    pub(crate) fn stub(dedupe: Arc<SignatureDedupe>) -> Self {
        let sender_config = SenderConfig {
            api_key: "test-key".to_owned(),
            ..SenderConfig::default()
        };
        Self {
            blockhash: BlockhashCache::new(),
            priority_fee: PriorityFeeCache::new(0),
            sender: HeliusSenderClient::new(sender_config).expect("a test Sender client"),
            ingest: None,
            dedupe,
            live_slots: Arc::new(LiveSlotState::new()),
            rpc_url: "http://127.0.0.1:1".to_owned(),
            client: reqwest::Client::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chains::solana::solana_sdk::pubkey::Pubkey;
    use crate::helius::sender::{SenderConfig, SenderRegion};

    fn swap_instructions(payer: &Pubkey) -> Vec<Instruction> {
        let recipient = Keypair::new().pubkey();
        vec![
            crate::chains::solana::solana_system_interface::instruction::transfer(
                payer, &recipient, 1_000,
            ),
        ]
    }

    #[test]
    fn a_copy_transaction_leads_with_sender_instructions_and_ends_with_the_swap() {
        use crate::chains::solana::solana_sdk::signature::Signer;
        let sender = HeliusSenderClient::new(SenderConfig {
            api_key: "k".to_owned(),
            region: SenderRegion::Fra,
            ..SenderConfig::default()
        })
        .expect("client");
        let payer = Keypair::new();
        let swap = swap_instructions(&payer.pubkey());
        let mut instructions = sender.sender_instructions(&payer.pubkey()).unwrap();
        instructions.extend_from_slice(&swap);
        let blockhash = Hash::new_unique();

        let transaction = VersionedTransaction::from(Transaction::new_signed_with_payer(
            &instructions,
            Some(&payer.pubkey()),
            &[&payer],
            blockhash,
        ));

        let message = match &transaction.message {
            crate::chains::solana::solana_sdk::message::VersionedMessage::Legacy(message) => {
                message
            }
            other => panic!("a copy transaction is a legacy message, got {other:?}"),
        };

        assert_eq!(message.header.num_required_signatures, 1);
        assert_eq!(transaction.signatures.len(), 1);
        assert_eq!(message.recent_blockhash, blockhash);
        assert_eq!(message.instructions.len(), 4);
        assert_eq!(message.instructions[0].data[0], 2);
        assert_eq!(message.instructions[1].data[0], 3);
    }
}
