// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! The one pre-send gate every swap transaction passes before it is sent.
//!
//! Jupiter, Raptor and the direct pool engine, on the main wallet and on the
//! wallet tools alike, hand their built transaction here, and only this module
//! asks a node to simulate or send a swap (guarded by
//! `tests/architecture_boundaries.rs`). The wallet's plain transactions —
//! transfers, account closes, burns — are sent and settled here too
//! ([`send_and_settle_signed`]), under the same outcome rule. The gate answers three questions in a
//! fixed order:
//!
//! 1. **Does it fit?** The serialized transaction is measured against what its
//!    message format may carry on the wire: `PACKET_DATA_SIZE`, 1,232 bytes,
//!    for both legacy and v0 messages. This is pure and costs nothing, and it is
//!    the only deterministic size check there is: an aggregator's own build
//!    simulation does not report size, and its account cap counts accounts while
//!    the packet counts bytes (a lookup-table account costs one byte, a static
//!    one thirty-two). A message version the locked SDK cannot represent is
//!    refused as [`NotSubmittedReason::UnsupportedFormat`] rather than guessed at.
//! 2. **Does the node accept it?** Simulation. A node that ran it and saw it
//!    fail, or that decoded the request and refused it
//!    ([`crate::rpc::RpcError::is_request_rejection`]), has answered, and the
//!    answer is a refusal. Only a node that could not answer at all is
//!    [`Verdict::NodeUnavailable`], the one verdict a caller may proceed
//!    through. A build an aggregator made is then handed to
//!    [`cost_guard::check`] with what the simulation saw: it inspects every
//!    top-level instruction of the message and the simulated run's effect on
//!    the wallet, and refuses a build that spends the native asset when no
//!    node could simulate it.
//! 3. **Was it sent, and what became of it?** A send the one node it reached
//!    refused as a malformed request, or whose preflight that node ran and saw
//!    fail, provably never reached the chain. Any
//!    other send outcome cannot prove that — the RPC manager may already have
//!    delivered the same bytes through the relay or another provider — so the
//!    transaction's own signature is settled from chain state, and only that
//!    verdict ([`Settled`]) says whether it landed, reverted, provably expired
//!    or is still unknown.
//!
//! Every refusal is a [`NotSubmittedReason`]: the typed "nothing was sent" the
//! fallback chain decides from. Once a send was attempted, every outcome
//! carries the signature.

use std::collections::HashMap;
use std::future::Future;
use std::time::Duration;

use base64::Engine;
use futures::stream::{FuturesUnordered, StreamExt};
use tokio::time::Instant;

use crate::chains::solana::access::{chain_access, AccountControl, MintLookup, SolanaChainAccess};
use crate::chains::solana::rpc::types::SimulationOutcome;
use crate::chains::solana::rpc::RpcClientMethods;
use crate::chains::solana::settlement::{
    classify_status, transaction_lookup, FinalizedTip, StatusRead, TransactionLookup,
};
use crate::chains::solana::solana_packet::PACKET_DATA_SIZE;
use crate::chains::solana::solana_sdk::{
    compute_budget::id as compute_budget_program,
    message::{compiled_instruction::CompiledInstruction, v0, Message, VersionedMessage},
    pubkey::Pubkey,
    signature::{Keypair, Signature, Signer},
    transaction::{Transaction, VersionedTransaction},
};
use crate::chains::solana::solana_transaction_status::{
    EncodedConfirmedTransactionWithStatusMeta, TransactionStatus,
};
use crate::chains::solana::swaps::cost_guard;
use crate::chains::solana::swaps::direct::compute::compute_unit_limit_from_measured;
use crate::chains::SignatureVerdict;
use crate::logger::{self, LogTag};
use crate::swaps::{NotSubmittedReason, Quote, Submission, SwapExecutionError};

/// How long a sent aggregator swap is settled before it is reported as
/// submitted but unconfirmed, and handed to verification.
const CONFIRMATION_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a plain wallet transaction is settled before its outcome is
/// reported as unknown.
const SIGNED_TRANSACTION_TIMEOUT: Duration = Duration::from_secs(60);

/// How often the settle loop re-sends the same signed transaction. The
/// signature is identical every time, so a duplicate landing is impossible:
/// this only fights the network having dropped the earlier copy.
const REBROADCAST_INTERVAL: Duration = Duration::from_secs(2);

/// How long one re-broadcast may take. A send tries the relay and then each
/// provider in turn, so the bound leaves room for that whole fallback; a copy
/// still unanswered by then is dropped, which changes nothing for the same
/// signed bytes. Re-broadcasts run beside the status polls, so a slow one never
/// delays the polls that decide the swap.
const REBROADCAST_TIMEOUT: Duration = Duration::from_secs(15);

/// How many re-broadcasts may be unanswered at once. A new copy is sent only
/// while fewer are outstanding, which bounds the relay and provider load a
/// hanging send can build up.
const MAX_REBROADCASTS_IN_FLIGHT: usize = 3;

/// How often the settle loop reads the finalized tip its expiry is judged
/// against.
const TIP_CHECK_INTERVAL: Duration = Duration::from_secs(4);

/// The high bit of a message's first byte marks a versioned message; the low
/// seven bits are the version.
const MESSAGE_VERSION_PREFIX: u8 = 0x80;

/// Bytes of one ed25519 signature on the wire.
const SIGNATURE_BYTES: usize = 64;

/// How long a Sender submission may take to answer before the same signed
/// bytes are handed to the node as well.
const SENDER_ANSWER_TIMEOUT: Duration = Duration::from_millis(2_000);

/// Where a swap's first send went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    /// The node, which ran its own preflight on the transaction.
    Preflight,
    /// The node, without a preflight: the gate already simulated these exact
    /// bytes.
    WithoutPreflight,
    /// Helius Sender, which carries the tip.
    Sender,
}

impl Channel {
    /// What the channel is called in the phase line.
    pub const fn label(self) -> &'static str {
        match self {
            Channel::Preflight => "node preflight",
            Channel::WithoutPreflight => "node without preflight",
            Channel::Sender => "Helius Sender",
        }
    }
}

/// The tip a Sender submission carries: lamports from the fee payer to the
/// Sender's tip account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SenderTip {
    pub account: Pubkey,
    pub lamports: u64,
}

/// Where the time of one swap went, from the first byte of the build to the
/// settle verdict.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Phases {
    /// Decoding the build and measuring it.
    pub prepare: Duration,
    /// The node's simulation.
    pub simulate: Duration,
    /// The cost guard and the compute-limit tightening.
    pub guard: Duration,
    /// Signing, the tip included.
    pub sign: Duration,
    /// The first send, up to its answer.
    pub send: Duration,
    /// The status reads that settled the swap.
    pub settle: Duration,
    /// How many status reads the settle step made.
    pub polls: u32,
    /// The channel the first copy went out on.
    pub channel: Option<Channel>,
}

impl Phases {
    /// The six phases added up.
    pub fn total(&self) -> Duration {
        self.prepare + self.simulate + self.guard + self.sign + self.send + self.settle
    }

    /// The one log line that reports where the time went.
    pub fn line(&self, router: &str) -> String {
        format!(
            "Swap phases via {router}: prepare {}ms, simulate {}ms, guard {}ms, sign {}ms, \
             send {}ms, settle {}ms ({} status reads), total {}ms, channel {}",
            self.prepare.as_millis(),
            self.simulate.as_millis(),
            self.guard.as_millis(),
            self.sign.as_millis(),
            self.send.as_millis(),
            self.settle.as_millis(),
            self.polls,
            self.total().as_millis(),
            self.channel.map_or("none", Channel::label),
        )
    }
}

/// Log where the time of one swap went.
pub fn log_phases(router: &str, phases: &Phases) {
    logger::info(LogTag::Swap, &phases.line(router));
}

/// The message formats this build can send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireFormat {
    Legacy,
    V0,
}

impl WireFormat {
    /// The most bytes a serialized transaction of this format may occupy.
    pub const fn size_limit(self) -> usize {
        match self {
            WireFormat::Legacy | WireFormat::V0 => PACKET_DATA_SIZE,
        }
    }
}

/// A serialized transaction that fits its format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Measured {
    pub format: WireFormat,
    pub bytes: usize,
    pub limit: usize,
}

/// A compact-u16 length prefix: up to three bytes of seven bits each. Returns
/// the value and how many bytes it took.
fn short_vec_len(bytes: &[u8]) -> Option<(usize, usize)> {
    let mut value = 0usize;
    for (index, byte) in bytes.iter().take(3).enumerate() {
        value |= usize::from(byte & 0x7f) << (7 * index);
        if byte & 0x80 == 0 {
            return Some((value, index + 1));
        }
    }
    None
}

/// The message format of serialized transaction bytes, read off the prefix
/// byte that follows the signatures, without decoding the message.
fn wire_format(bytes: &[u8]) -> Result<WireFormat, NotSubmittedReason> {
    let truncated = || NotSubmittedReason::BuildUnusable {
        detail: "the transaction bytes end before its message".to_owned(),
    };
    let (signatures, prefix_len) = short_vec_len(bytes).ok_or_else(truncated)?;
    let message_start = signatures
        .checked_mul(SIGNATURE_BYTES)
        .and_then(|signature_bytes| signature_bytes.checked_add(prefix_len))
        .ok_or_else(truncated)?;
    let prefix = *bytes.get(message_start).ok_or_else(truncated)?;
    if prefix & MESSAGE_VERSION_PREFIX == 0 {
        return Ok(WireFormat::Legacy);
    }
    match prefix & !MESSAGE_VERSION_PREFIX {
        0 => Ok(WireFormat::V0),
        version => Err(NotSubmittedReason::UnsupportedFormat { version }),
    }
}

/// Measure serialized transaction bytes against their format's limit.
pub fn measure(bytes: &[u8]) -> Result<Measured, NotSubmittedReason> {
    let format = wire_format(bytes)?;
    let limit = format.size_limit();
    if bytes.len() > limit {
        return Err(NotSubmittedReason::TransactionTooLarge {
            bytes: bytes.len(),
            limit,
        });
    }
    Ok(Measured {
        format,
        bytes: bytes.len(),
        limit,
    })
}

/// Measure a transaction exactly as it would be sent.
pub fn measure_transaction(
    transaction: &VersionedTransaction,
) -> Result<Measured, NotSubmittedReason> {
    let bytes = bincode::serialize(transaction).map_err(|e| NotSubmittedReason::BuildUnusable {
        detail: format!("the transaction does not serialize: {e}"),
    })?;
    measure(&bytes)
}

/// What the gate concluded about a transaction before it was sent.
#[derive(Debug, Clone)]
pub enum Verdict {
    /// It fits its format and simulated without error.
    Cleared(SimulationOutcome),
    /// It fits, and the node ran it and saw it fail. The outcome carries the
    /// program error and logs.
    Failed(SimulationOutcome),
    /// It was refused before a node ran it: too large, an unsupported format,
    /// or a request the node refused to decode.
    Refused(NotSubmittedReason),
    /// No node could answer. The only verdict a caller may proceed through:
    /// an unreadable node is not evidence about the transaction.
    NodeUnavailable { detail: String },
}

/// The verdict a simulation result amounts to.
pub fn simulation_verdict(result: crate::Result<SimulationOutcome>) -> Verdict {
    match result {
        Ok(outcome) if outcome.succeeded() => Verdict::Cleared(outcome),
        Ok(outcome) => Verdict::Failed(outcome),
        Err(crate::Error::Rpc(error)) if error.is_request_rejection() => {
            Verdict::Refused(NotSubmittedReason::RequestRejected {
                detail: error.to_string(),
            })
        }
        Err(error) => Verdict::NodeUnavailable {
            detail: error.to_string(),
        },
    }
}

/// The program error plus the last log lines, which name the failing program.
pub fn simulation_failure_detail(outcome: &SimulationOutcome) -> String {
    let skip = outcome.logs.len().saturating_sub(3);
    let last_logs = outcome.logs[skip..].join(" | ");
    format!("{} {last_logs}", outcome.failure_detail())
        .trim()
        .to_owned()
}

/// Measure `transaction`, then simulate it.
pub async fn gate(transaction: &VersionedTransaction) -> Verdict {
    if let Err(reason) = measure_transaction(transaction) {
        return Verdict::Refused(reason);
    }
    simulation_verdict(SwapNode::simulate(chain_access(), transaction).await)
}

/// Why a send request returned no signature.
#[derive(Debug, Clone)]
enum SendFailure {
    /// Provably never sent: refused before or by the request itself.
    NotSent(NotSubmittedReason),
    /// The send failed in a way that cannot prove the transaction never
    /// reached a node.
    Unproven(crate::Error),
}

/// Classify a failed send request.
///
/// `preflight_ran` says whether a node ran its preflight on this send. Without
/// one, a preflight failure proves nothing: the node may have forwarded the
/// transaction all the same.
fn send_failure(error: crate::Error, preflight_ran: bool) -> SendFailure {
    match error {
        crate::Error::Rpc(rejection) if rejection.is_request_rejection() => {
            SendFailure::NotSent(NotSubmittedReason::RequestRejected {
                detail: rejection.to_string(),
            })
        }
        // The node simulated the send itself, saw it fail and never forwarded
        // it: the same answer a pre-send simulation gives.
        crate::Error::Rpc(refusal) if preflight_ran && refusal.is_preflight_refusal() => {
            SendFailure::NotSent(NotSubmittedReason::SimulationFailed {
                detail: refusal.to_string(),
            })
        }
        // The chain access refused before dispatching anything.
        crate::Error::Chains(refusal) if refusal.is_access_refusal() => {
            SendFailure::NotSent(NotSubmittedReason::ServicePaused {
                detail: refusal.to_string(),
            })
        }
        other => SendFailure::Unproven(other),
    }
}

/// The node calls a swap's simulate, send and settle steps make. The chain
/// access facade is the production node; tests drive the same steps against a
/// scripted one.
pub trait SwapNode: Sync {
    /// Simulate without signature verification.
    fn simulate(
        &self,
        transaction: &VersionedTransaction,
    ) -> impl Future<Output = crate::Result<SimulationOutcome>> + Send;
    /// Hand signed bytes to the network.
    fn send(
        &self,
        transaction: &VersionedTransaction,
    ) -> impl Future<Output = crate::Result<Signature>> + Send;
    /// Hand signed bytes to the network without asking the node to preflight
    /// them. A node that cannot leave its preflight out sends them the plain
    /// way.
    fn send_skipping_preflight(
        &self,
        transaction: &VersionedTransaction,
    ) -> impl Future<Output = crate::Result<Signature>> + Send {
        self.send(transaction)
    }
    /// Whether [`Self::send_skipping_preflight`] really leaves the node's
    /// preflight out. Only then is a preflight failure of a send that skipped
    /// it no proof that the transaction was never forwarded.
    fn skips_preflight(&self) -> bool {
        false
    }
    /// The tip a Sender submission through this node carries, or why there is
    /// none.
    fn sender_tip(&self) -> Result<SenderTip, String> {
        Err("this node submits through no Sender".to_owned())
    }
    /// Hand signed bytes to the Sender. The answer is the signature the
    /// Sender reports; it is trusted only when it is the transaction's own.
    fn send_through_sender(
        &self,
        transaction: &VersionedTransaction,
    ) -> impl Future<Output = Result<Signature, String>> + Send {
        let _ = transaction;
        std::future::ready(Err("this node submits through no Sender".to_owned()))
    }
    /// One signature's status, `None` while the node does not know it, with
    /// the slot the node answered at.
    fn status(
        &self,
        signature: &Signature,
    ) -> impl Future<Output = crate::Result<(u64, Option<TransactionStatus>)>> + Send;
    /// The finalized tip an expiry is judged against.
    fn finalized_tip(&self) -> impl Future<Output = crate::Result<FinalizedTip>> + Send;
    /// The executed transaction for a signature, `None` when the chain holds none.
    fn transaction(
        &self,
        signature: &Signature,
    ) -> impl Future<Output = crate::Result<Option<EncodedConfirmedTransactionWithStatusMeta>>> + Send;
    /// What each mint is, in order.
    fn mint_facts(
        &self,
        mints: &[String],
    ) -> impl Future<Output = crate::Result<Vec<MintLookup>>> + Send;
    /// Who controls each existing account; a missing account is absent.
    fn account_controls(
        &self,
        addresses: &[String],
    ) -> impl Future<Output = crate::Result<HashMap<String, AccountControl>>> + Send;
    /// The epoch the node is in.
    fn epoch(&self) -> impl Future<Output = crate::Result<u64>> + Send;
    /// How long the settle loop waits between status reads, `elapsed` after
    /// the send.
    fn status_poll_interval(&self, elapsed: Duration) -> Duration;
}

/// Simulation and submission dispatch over the access backends here, so the
/// gate is the only place a transaction reaches a node.
impl SwapNode for SolanaChainAccess {
    async fn simulate(
        &self,
        transaction: &VersionedTransaction,
    ) -> crate::Result<SimulationOutcome> {
        match self {
            SolanaChainAccess::OwnRpc(backend) => {
                backend.client().simulate_transaction(transaction).await
            }
            SolanaChainAccess::Service(backend) => backend.simulate(transaction).await,
        }
    }

    async fn send(&self, transaction: &VersionedTransaction) -> crate::Result<Signature> {
        match self {
            SolanaChainAccess::OwnRpc(backend) => {
                backend.client().send_transaction(transaction).await
            }
            SolanaChainAccess::Service(backend) => backend.send(transaction).await,
        }
    }

    async fn send_skipping_preflight(
        &self,
        transaction: &VersionedTransaction,
    ) -> crate::Result<Signature> {
        match self {
            SolanaChainAccess::OwnRpc(backend) => {
                backend.client().send_skipping_preflight(transaction).await
            }
            SolanaChainAccess::Service(backend) => backend.send(transaction).await,
        }
    }

    fn skips_preflight(&self) -> bool {
        matches!(self, SolanaChainAccess::OwnRpc(_))
    }

    fn sender_tip(&self) -> Result<SenderTip, String> {
        match self {
            SolanaChainAccess::OwnRpc(backend) => backend.sender_tip(),
            SolanaChainAccess::Service(_) => {
                Err("the service relay submits through no Sender".to_owned())
            }
        }
    }

    async fn send_through_sender(
        &self,
        transaction: &VersionedTransaction,
    ) -> Result<Signature, String> {
        match self {
            SolanaChainAccess::OwnRpc(backend) => backend.send_through_sender(transaction).await,
            SolanaChainAccess::Service(_) => {
                Err("the service relay submits through no Sender".to_owned())
            }
        }
    }

    async fn status(
        &self,
        signature: &Signature,
    ) -> crate::Result<(u64, Option<TransactionStatus>)> {
        let (slot, statuses) = self
            .signature_statuses(std::slice::from_ref(signature))
            .await?;
        Ok((slot, statuses.into_iter().next().flatten()))
    }

    async fn finalized_tip(&self) -> crate::Result<FinalizedTip> {
        SolanaChainAccess::finalized_tip(self).await
    }

    async fn transaction(
        &self,
        signature: &Signature,
    ) -> crate::Result<Option<EncodedConfirmedTransactionWithStatusMeta>> {
        SolanaChainAccess::transaction(self, signature).await
    }

    async fn mint_facts(&self, mints: &[String]) -> crate::Result<Vec<MintLookup>> {
        self.mints(mints, false).await
    }

    async fn account_controls(
        &self,
        addresses: &[String],
    ) -> crate::Result<HashMap<String, AccountControl>> {
        SolanaChainAccess::account_controls(self, addresses).await
    }

    async fn epoch(&self) -> crate::Result<u64> {
        SolanaChainAccess::epoch(self).await
    }

    fn status_poll_interval(&self, elapsed: Duration) -> Duration {
        SolanaChainAccess::status_poll_interval(self, elapsed)
    }
}

/// What became of a transaction that was handed to a node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Settled {
    /// Confirmed without error.
    Landed,
    /// Confirmed, and the chain reports it failed: it moved nothing but its
    /// fee, and it can never land again.
    Reverted { detail: String },
    /// Never seen, and its blockhash provably expired: past the last block the
    /// blockhash was valid for, a node that had reached the expiry did not know
    /// the signature and the chain holds no transaction for it
    /// ([`crate::chains::solana::settlement::classify_status`]), so it can never
    /// land, by any node.
    Expired {
        last_valid_block_height: u64,
        current_block_height: u64,
    },
    /// Neither confirmed nor provably dead within the wait. It may still land.
    Unsettled { waited_ms: u64 },
}

/// Send a signed transaction through the node's preflight and settle it.
///
/// The node runs its own preflight on the transaction, so a preflight failure
/// of the send proves the node never forwarded it.
pub async fn send_and_settle<N: SwapNode>(
    node: &N,
    transaction: &VersionedTransaction,
    last_valid_block_height: Option<u64>,
    timeout: Duration,
) -> Result<(Signature, Settled), NotSubmittedReason> {
    send_and_settle_over(
        node,
        Channel::Preflight,
        transaction,
        last_valid_block_height,
        timeout,
        &mut Phases::default(),
    )
    .await
}

/// Send a signed transaction over `channel` and settle it, recording the send
/// and settle phases in `phases`.
///
/// Returns a reason only when the transaction provably never reached a node:
/// it does not measure, carries no signature, or the one node the request
/// reached refused the request itself or failed a preflight it ran. Once the request may have reached a
/// node, the result is the transaction's own signature with a settle verdict,
/// whatever the send answered: an unanswered, failed or unreadable send is
/// settled from chain state exactly like an accepted one, so nothing that may
/// land is ever reported as a failure with no signature.
///
/// [`Channel::Sender`] offers the transaction to the Sender first and takes the
/// Sender's answer only when it is the transaction's own signature. Any other
/// answer is not a delivery: the same signed bytes, tip included, are handed to
/// the node instead, and the swap settles from chain state as ever.
///
/// `last_valid_block_height` is the last block the transaction's blockhash is
/// valid for. Without it, a transaction that never lands ends
/// [`Settled::Unsettled`] rather than provably [`Settled::Expired`].
pub async fn send_and_settle_over<N: SwapNode>(
    node: &N,
    channel: Channel,
    transaction: &VersionedTransaction,
    last_valid_block_height: Option<u64>,
    timeout: Duration,
    phases: &mut Phases,
) -> Result<(Signature, Settled), NotSubmittedReason> {
    measure_transaction(transaction)?;
    let signature =
        *transaction
            .signatures
            .first()
            .ok_or_else(|| NotSubmittedReason::BuildUnusable {
                detail: "the transaction carries no signature".to_owned(),
            })?;

    let sent_at = Instant::now();
    let answer = match channel {
        Channel::Sender => match ask_sender(node, transaction).await {
            // Only the transaction's own signature is the Sender taking it.
            Ok(answered) if Some(answered) == transaction.signatures.first().copied() => {
                Ok(answered)
            }
            other => {
                let detail = match other {
                    Ok(answered) => {
                        format!("it answered {answered}, which is not this signature")
                    }
                    Err(detail) => detail,
                };
                logger::warning(
                    LogTag::Swap,
                    &format!(
                        "Helius Sender did not take {signature} ({detail}); the same signed \
                         bytes go to the node"
                    ),
                );
                node.send_skipping_preflight(transaction).await
            }
        },
        Channel::Preflight => node.send(transaction).await,
        Channel::WithoutPreflight => node.send_skipping_preflight(transaction).await,
    };
    phases.send = sent_at.elapsed();
    phases.channel = Some(channel);

    if let Err(error) = answer {
        let preflight_ran = match channel {
            Channel::Preflight => true,
            Channel::WithoutPreflight => !node.skips_preflight(),
            // A Sender that did not take the swap handed it to a send that left
            // the preflight out, whatever the node can do.
            Channel::Sender => false,
        };
        match send_failure(error, preflight_ran) {
            SendFailure::NotSent(reason) => return Err(reason),
            SendFailure::Unproven(error) => logger::warning(
                LogTag::Swap,
                &format!(
                    "Send of {signature} returned no answer that proves it was not delivered \
                     ({error}); settling it from chain state"
                ),
            ),
        }
    }
    let settled_at = Instant::now();
    let settled = settle(
        node,
        channel,
        transaction,
        &signature,
        last_valid_block_height,
        timeout,
        &mut phases.polls,
    )
    .await;
    phases.settle = settled_at.elapsed();
    Ok((signature, settled))
}

/// Ask the Sender to take `transaction`, and report the signature it answered
/// with or why it did not take it. A Sender that does not answer within
/// [`SENDER_ANSWER_TIMEOUT`] is treated as one that did not take it.
async fn ask_sender<N: SwapNode>(
    node: &N,
    transaction: &VersionedTransaction,
) -> Result<Signature, String> {
    match tokio::time::timeout(SENDER_ANSWER_TIMEOUT, node.send_through_sender(transaction)).await {
        Ok(answer) => answer,
        Err(_) => Err(format!(
            "no answer within {}ms",
            SENDER_ANSWER_TIMEOUT.as_millis()
        )),
    }
}

/// Hand `transaction` to the node the way `channel` sends it: a swap the gate
/// cleared was already simulated as these exact bytes, so the node's own
/// preflight is left out, on the first copy and on every re-broadcast.
async fn send_over<N: SwapNode>(
    node: &N,
    channel: Channel,
    transaction: &VersionedTransaction,
) -> crate::Result<Signature> {
    match channel {
        Channel::Preflight => node.send(transaction).await,
        Channel::WithoutPreflight | Channel::Sender => {
            node.send_skipping_preflight(transaction).await
        }
    }
}

/// What one read of the chain told the settle loop.
enum Poll {
    /// The transaction reached a terminal state.
    Settled(Settled),
    /// Not decided: unconfirmed, inside its validity window, or unreadable.
    /// An unreadable node is not evidence of anything.
    Pending,
}

/// Read the signature once and decide it by the settlement rule. Every read
/// that came back counts in `polls`, the one that decides the swap included.
async fn poll<N: SwapNode>(
    node: &N,
    signature: &Signature,
    last_valid_block_height: Option<u64>,
    tip: Option<FinalizedTip>,
    polls: &mut u32,
) -> Poll {
    let (read_slot, status) = match node.status(signature).await {
        Ok(read) => {
            *polls += 1;
            read
        }
        Err(e) => {
            logger::debug(
                LogTag::Swap,
                &format!(
                    "Could not read the status of {signature} this round; an unreadable node \
                     is not evidence the swap failed: {e}"
                ),
            );
            return Poll::Pending;
        }
    };
    let failure = |err: Option<String>| Settled::Reverted {
        detail: err.unwrap_or_default(),
    };
    match classify_status(status.as_ref(), read_slot, last_valid_block_height, tip) {
        StatusRead::Decided(SignatureVerdict::Landed) => Poll::Settled(Settled::Landed),
        StatusRead::Decided(SignatureVerdict::FailedOnChain) => Poll::Settled(failure(
            status
                .and_then(|status| status.err)
                .map(|err| err.to_string()),
        )),
        StatusRead::Decided(SignatureVerdict::Pending | SignatureVerdict::NotLanded) => {
            Poll::Pending
        }
        StatusRead::LookUpTransaction => {
            match transaction_lookup(node.transaction(signature).await) {
                TransactionLookup::Executed { error: None } => Poll::Settled(Settled::Landed),
                TransactionLookup::Executed { error } => Poll::Settled(failure(error)),
                TransactionLookup::Unreadable => Poll::Pending,
                TransactionLookup::Missing => {
                    let (Some(last_valid_block_height), Some(tip)) = (last_valid_block_height, tip)
                    else {
                        return Poll::Pending;
                    };
                    logger::info(
                        LogTag::Swap,
                        &format!(
                            "Transaction {signature} is dead: its blockhash expired at block \
                             {last_valid_block_height}, the finalized block is {}, and no \
                             node holds the signature",
                            tip.block_height
                        ),
                    );
                    Poll::Settled(Settled::Expired {
                        last_valid_block_height,
                        current_block_height: tip.block_height,
                    })
                }
            }
        }
    }
}

/// Poll for a landed signature, re-broadcasting the same signed transaction
/// against network drops, until it lands, fails at `Confirmed`, its blockhash
/// provably expires with the signature unseen, or `timeout` runs out.
///
/// Whether the transaction is dead is decided by the settlement rule
/// ([`classify_status`]) against the last finalized tip read, which is always
/// read before the status it judges.
async fn settle<N: SwapNode>(
    node: &N,
    channel: Channel,
    transaction: &VersionedTransaction,
    signature: &Signature,
    last_valid_block_height: Option<u64>,
    timeout: Duration,
    polls: &mut u32,
) -> Settled {
    let started = Instant::now();
    let deadline = started + timeout;
    let mut last_rebroadcast = Instant::now();
    let mut last_tip_check = Instant::now();
    let mut tip: Option<FinalizedTip> = None;
    let mut rebroadcasts = FuturesUnordered::new();

    loop {
        if let Poll::Settled(settled) =
            poll(node, signature, last_valid_block_height, tip, polls).await
        {
            return settled;
        }

        if Instant::now() >= deadline {
            return Settled::Unsettled {
                waited_ms: timeout.as_millis() as u64,
            };
        }

        if last_rebroadcast.elapsed() >= REBROADCAST_INTERVAL
            && rebroadcasts.len() < MAX_REBROADCASTS_IN_FLIGHT
        {
            last_rebroadcast = Instant::now();
            rebroadcasts.push(tokio::time::timeout(
                REBROADCAST_TIMEOUT,
                send_over(node, channel, transaction),
            ));
        }

        if last_valid_block_height.is_some() && last_tip_check.elapsed() >= TIP_CHECK_INTERVAL {
            last_tip_check = Instant::now();
            if let Ok(read) = node.finalized_tip().await {
                tip = Some(read);
            }
        }

        let pause = tokio::time::sleep(node.status_poll_interval(started.elapsed()));
        tokio::pin!(pause);
        loop {
            tokio::select! {
                _ = &mut pause => break,
                Some(answer) = rebroadcasts.next() => log_rebroadcast(signature, answer),
            }
        }
    }
}

/// Logs how one re-broadcast was answered.
fn log_rebroadcast(
    signature: &Signature,
    answer: std::result::Result<crate::Result<Signature>, tokio::time::error::Elapsed>,
) {
    match answer {
        Err(_) => logger::debug(
            LogTag::Swap,
            &format!(
                "Re-broadcast of {signature} took longer than {}ms and was dropped",
                REBROADCAST_TIMEOUT.as_millis()
            ),
        ),
        Ok(Ok(_)) => logger::info(
            LogTag::Swap,
            &format!("Re-broadcast {signature}: the network may have dropped the earlier copy"),
        ),
        Ok(Err(e)) => logger::debug(
            LogTag::Swap,
            &format!(
                "Re-broadcast of {signature} was not accepted (an 'already processed' response \
                 is a good sign, not a failure): {e}"
            ),
        ),
    }
}

/// `transaction` with a transfer of `tip` from the fee payer appended as its
/// last instruction, signed by `signer`.
///
/// The tip is a plain system transfer, so the system program must already be
/// one of the message's static keys. The tip account is added as a new
/// writable unsigned key just before the read-only unsigned keys, and every
/// instruction index at or past that position moves up by one; a build that
/// already names the tip account is refused rather than changed further. The
/// result is measured again, so a tip that does not fit is refused instead of
/// sent.
pub fn append_tip(
    transaction: &VersionedTransaction,
    tip: SenderTip,
    signer: &Keypair,
) -> Result<VersionedTransaction, String> {
    let payer = signer.pubkey();
    let (header, mut keys, mut instructions, blockhash, lookups, versioned) =
        match &transaction.message {
            VersionedMessage::Legacy(message) => (
                message.header,
                message.account_keys.clone(),
                message.instructions.clone(),
                message.recent_blockhash,
                Vec::new(),
                false,
            ),
            VersionedMessage::V0(message) => (
                message.header,
                message.account_keys.clone(),
                message.instructions.clone(),
                message.recent_blockhash,
                message.address_table_lookups.clone(),
                true,
            ),
        };
    if keys.first() != Some(&payer) {
        return Err("the fee payer is not the signing wallet".to_owned());
    }
    if keys.contains(&tip.account) {
        return Err("the build already names the tip account".to_owned());
    }
    let system = crate::chains::solana::solana_system_interface::program::ID;
    let system_index = keys.iter().position(|key| *key == system).ok_or_else(|| {
        "the build does not name the system program among its static keys".to_owned()
    })?;
    let at = keys.len() - usize::from(header.num_readonly_unsigned_accounts);
    let lookup_keys: usize = lookups
        .iter()
        .map(|lookup| lookup.readonly_indexes.len() + lookup.writable_indexes.len())
        .sum();
    if keys.len() + lookup_keys + 1 > 256 {
        return Err("the build has no room for one more account".to_owned());
    }
    keys.insert(at, tip.account);
    // The new key sits at `at`, so every index the message already used at or
    // past that position names the next key from here on.
    let shift = |index: u8| -> Result<u8, String> {
        if usize::from(index) >= at {
            index.checked_add(1).ok_or_else(|| {
                "an instruction names an account beyond the addressable range".to_owned()
            })
        } else {
            Ok(index)
        }
    };
    for instruction in &mut instructions {
        instruction.program_id_index = shift(instruction.program_id_index)?;
        for account in &mut instruction.accounts {
            *account = shift(*account)?;
        }
    }
    let transfer = crate::chains::solana::solana_system_interface::instruction::transfer(
        &payer,
        &tip.account,
        tip.lamports,
    );
    let index_of = |position: usize| -> Result<u8, String> {
        u8::try_from(position).map_err(|_| "the tip instruction is not addressable".to_owned())
    };
    let program_id_index = if system_index >= at {
        index_of(system_index + 1)?
    } else {
        index_of(system_index)?
    };
    instructions.push(CompiledInstruction {
        program_id_index,
        accounts: vec![0, index_of(at)?],
        data: transfer.data,
    });
    let message = if versioned {
        VersionedMessage::V0(v0::Message {
            header,
            account_keys: keys,
            recent_blockhash: blockhash,
            instructions,
            address_table_lookups: lookups,
        })
    } else {
        VersionedMessage::Legacy(Message {
            header,
            account_keys: keys,
            recent_blockhash: blockhash,
            instructions,
        })
    };
    let tipped = VersionedTransaction {
        signatures: vec![signer.sign_message(&message.serialize())],
        message,
    };
    measure_transaction(&tipped)
        .map_err(|reason| format!("the tipped transaction is not sendable: {reason}"))?;
    Ok(tipped)
}

/// The channel a swap goes out on and the bytes it goes out as when it was
/// asked to carry `tip` through the Sender: the tipped transaction on
/// [`Channel::Sender`], or the untouched transaction on the node without a
/// preflight when the tip cannot be added.
pub fn tipped_for_sender(
    transaction: &VersionedTransaction,
    tip: SenderTip,
    signer: &Keypair,
    router: &str,
) -> (Channel, Option<VersionedTransaction>) {
    match append_tip(transaction, tip, signer) {
        Ok(tipped) => (Channel::Sender, Some(tipped)),
        Err(detail) => {
            logger::warning(
                LogTag::Swap,
                &format!("{router} swap stays on the node: the tip was not added ({detail})"),
            );
            (Channel::WithoutPreflight, None)
        }
    }
}

/// Whether the swap itself pays for a tip of `tip_lamports`: it spends the
/// native coin, or it returns at least that much of it whatever the route
/// does. A swap between two tokens never carries a tip.
pub fn tip_is_covered(quote: &Quote, tip_lamports: u64) -> bool {
    let native = crate::chains::adapter_for(quote.chain).native_asset_address();
    if quote.input_mint == native {
        return true;
    }
    quote.output_mint == native
        && quote.minimum_output_amount.raw() >= u128::from(tip_lamports)
}

/// Lower the compute-unit limit a compiled transaction requests to what its
/// simulation measured, plus the margin the direct engine applies.
///
/// The prioritization fee is charged on the limit a transaction REQUESTS, and an
/// aggregator whose own build simulation failed falls back to the runtime
/// ceiling of 1,400,000 units. Only ever lowers: simulation ran against
/// slightly older state, and a real execution can cost more. Returns the
/// requested and the tightened limit when it changed anything.
pub fn tighten_compute_unit_limit(
    transaction: &mut VersionedTransaction,
    units_consumed: u64,
) -> Option<(u32, u32)> {
    let program = compute_budget_program();
    let measured = compute_unit_limit_from_measured(units_consumed);
    let (keys, instructions) = match &mut transaction.message {
        VersionedMessage::Legacy(message) => (&message.account_keys, &mut message.instructions),
        VersionedMessage::V0(message) => (&message.account_keys, &mut message.instructions),
    };
    let instruction = instructions.iter_mut().find(|instruction| {
        keys.get(usize::from(instruction.program_id_index)) == Some(&program)
            && instruction.data.len() == 5
            && instruction.data[0] == 2
    })?;
    let requested = u32::from_le_bytes(instruction.data[1..5].try_into().ok()?);
    if measured >= requested {
        return None;
    }
    instruction.data[1..5].copy_from_slice(&measured.to_le_bytes());
    Some((requested, measured))
}

/// Whether the gate may lower a built swap's compute-unit limit to what its
/// simulation measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComputeLimit {
    /// Lower the requested limit to the measured units plus margin
    /// ([`tighten_compute_unit_limit`]), so the prioritization fee is charged on
    /// what the swap uses rather than on the aggregator's ceiling.
    TightenToMeasured,
    /// Send the limit the router built. A program that plans its own work from
    /// the compute budget it is given fails under a limit sized to what it
    /// consumed: Raptor's JIT swap refuses a hop plan the remaining budget cannot
    /// carry (`InvalidJitPlan`, custom error 6026) although the same route uses
    /// far fewer units than the built limit.
    AsBuilt,
}

/// The wire bytes of a transaction an aggregator returned base64-encoded,
/// exactly as [`submit_built_swap`] receives them before measuring and signing.
pub fn built_transaction_bytes(transaction_base64: &str) -> Result<Vec<u8>, NotSubmittedReason> {
    base64::engine::general_purpose::STANDARD
        .decode(transaction_base64)
        .map_err(|e| NotSubmittedReason::BuildUnusable {
            detail: format!("the transaction is not base64: {e}"),
        })
}

/// Gate, sign, send and settle a transaction an aggregator built for `quote`.
///
/// A swap asked to go out as [`Submission::Sender`] is offered to the Sender
/// with the tip appended when the gate cleared it and the swap pays for the
/// tip itself; every other swap goes to the node, without a second preflight
/// once the gate cleared it.
///
/// Every failure before the send is a [`SwapExecutionError::NotSubmitted`].
/// Once sent, the outcome follows the settle verdict: a confirmed swap returns
/// its signature, a confirmed revert is
/// [`crate::chains::ExecutionFailure::Reverted`], a provably expired one is
/// [`crate::chains::ExecutionFailure::Expired`], and one that is neither
/// carries its signature as
/// [`crate::chains::ExecutionFailure::ConfirmationTimeout`], so it is
/// reconciled, never sent again. `last_valid_block_height` is the build's own
/// report of its blockhash's validity, when the aggregator gives one.
pub async fn submit_built_swap(
    router: &'static str,
    compute_limit: ComputeLimit,
    transaction_base64: &str,
    last_valid_block_height: Option<u64>,
    quote: &Quote,
    signer: &Keypair,
    submission: Submission,
) -> crate::Result<Signature> {
    submit_on(
        chain_access(),
        router,
        compute_limit,
        transaction_base64,
        last_valid_block_height,
        quote,
        signer,
        submission,
        CONFIRMATION_TIMEOUT,
    )
    .await
}

async fn submit_on<N: SwapNode>(
    node: &N,
    router: &'static str,
    compute_limit: ComputeLimit,
    transaction_base64: &str,
    last_valid_block_height: Option<u64>,
    quote: &Quote,
    signer: &Keypair,
    submission: Submission,
    timeout: Duration,
) -> crate::Result<Signature> {
    let not_submitted = |reason| {
        crate::Error::Swaps(SwapExecutionError::NotSubmitted {
            router: router.to_owned(),
            reason,
        })
    };

    let started = Instant::now();
    let mut phases = Phases::default();
    let bytes = built_transaction_bytes(transaction_base64).map_err(not_submitted)?;
    let measured = measure(&bytes).map_err(not_submitted)?;
    let mut transaction: VersionedTransaction = bincode::deserialize(&bytes).map_err(|e| {
        not_submitted(NotSubmittedReason::BuildUnusable {
            detail: format!("the transaction does not decode: {e}"),
        })
    })?;
    if transaction.message.static_account_keys().first() != Some(&signer.pubkey()) {
        return Err(not_submitted(NotSubmittedReason::BuildUnusable {
            detail: "the transaction's fee payer is not the signing wallet".to_owned(),
        }));
    }
    // Only the wallet signs, in slot 0, after the compute limit is tightened.
    // A build that needs a second signature could never be accepted once its
    // message changes, and simulation (`sigVerify: false`) would not notice.
    if transaction.message.header().num_required_signatures != 1
        || transaction.signatures.len() != 1
    {
        return Err(not_submitted(NotSubmittedReason::BuildUnusable {
            detail: format!(
                "the transaction needs {} signatures and carries {} slots; only the wallet's \
                 own signature can be supplied",
                transaction.message.header().num_required_signatures,
                transaction.signatures.len()
            ),
        }));
    }
    logger::debug(
        LogTag::Swap,
        &format!(
            "{router} transaction is {} of {} bytes ({:?})",
            measured.bytes, measured.limit, measured.format
        ),
    );

    phases.prepare = started.elapsed();

    // Built on the aggregator's host and signed with the wallet's key, so the
    // cost guard inspects every top-level instruction of the message and what
    // the simulated run does with the wallet before anything is signed.
    let simulated_at = Instant::now();
    let verdict = simulation_verdict(node.simulate(&transaction).await);
    phases.simulate = simulated_at.elapsed();
    let cleared = match verdict {
        Verdict::Cleared(outcome) => {
            let guarded_at = Instant::now();
            cost_guard::check(
                node,
                router,
                &transaction,
                cost_guard::Simulated::Ran(&outcome),
                quote,
            )
            .await?;
            let measured_units = outcome
                .units_consumed
                .filter(|_| compute_limit == ComputeLimit::TightenToMeasured);
            if let Some(units) = measured_units {
                if let Some((requested, tightened)) =
                    tighten_compute_unit_limit(&mut transaction, units)
                {
                    logger::info(
                        LogTag::Swap,
                        &format!(
                            "{router} compute limit tightened from {requested} to {tightened} \
                             units after simulation measured {units}"
                        ),
                    );
                }
            }
            phases.guard = guarded_at.elapsed();
            true
        }
        Verdict::Failed(outcome) => {
            return Err(not_submitted(NotSubmittedReason::SimulationFailed {
                detail: simulation_failure_detail(&outcome),
            }));
        }
        Verdict::Refused(reason) => return Err(not_submitted(reason)),
        Verdict::NodeUnavailable { detail } => {
            let guarded_at = Instant::now();
            cost_guard::check(
                node,
                router,
                &transaction,
                cost_guard::Simulated::Unavailable { detail: &detail },
                quote,
            )
            .await?;
            phases.guard = guarded_at.elapsed();
            false
        }
    };

    let signed_at = Instant::now();
    transaction.signatures[0] = signer.sign_message(&transaction.message.serialize());
    // Only a swap the gate cleared as these exact bytes, minus the tip, may
    // go out tipped: the tip is a plain transfer appended after the check, and
    // a swap whose simulation did not run was never checked at all.
    let tipped = match (cleared, submission) {
        (true, Submission::Sender) => match node.sender_tip() {
            Ok(tip) if tip_is_covered(quote, tip.lamports) => {
                tipped_for_sender(&transaction, tip, signer, router).1
            }
            Ok(tip) => {
                logger::debug(
                    LogTag::Swap,
                    &format!(
                        "{router} swap stays on the node: its guaranteed proceeds of {} are \
                         below the tip of {}",
                        quote.minimum_output_amount.raw(),
                        tip.lamports
                    ),
                );
                None
            }
            Err(detail) => {
                logger::debug(
                    LogTag::Swap,
                    &format!("{router} swap stays on the node: {detail}"),
                );
                None
            }
        },
        _ => None,
    };
    phases.sign = signed_at.elapsed();
    let channel = if tipped.is_some() {
        Channel::Sender
    } else if cleared {
        Channel::WithoutPreflight
    } else {
        Channel::Preflight
    };
    let to_send = tipped.as_ref().unwrap_or(&transaction);

    let (signature, settled) = send_and_settle_over(
        node,
        channel,
        to_send,
        last_valid_block_height,
        timeout,
        &mut phases,
    )
    .await
    .map_err(not_submitted)?;
    log_phases(router, &phases);
    landed(signature, settled)
        .map_err(|failure| crate::Error::Solana(crate::chains::solana::Error::Execution(failure)))
}

/// The signature of a landed transaction, or the settle verdict as an
/// execution failure that names the signature.
fn landed(
    signature: Signature,
    settled: Settled,
) -> Result<Signature, crate::chains::ExecutionFailure> {
    let reference = signature.to_string();
    Err(match settled {
        Settled::Landed => return Ok(signature),
        Settled::Reverted { detail } => {
            crate::chains::ExecutionFailure::Reverted { reference, detail }
        }
        Settled::Expired {
            last_valid_block_height,
            current_block_height,
        } => crate::chains::ExecutionFailure::Expired {
            reference,
            last_valid_block_height,
            current_block_height,
        },
        Settled::Unsettled { waited_ms } => crate::chains::ExecutionFailure::ConfirmationTimeout {
            reference,
            waited_ms,
        },
    })
}

/// Send a signed wallet transaction that is not a swap — a transfer, an
/// account close, a burn — and settle it by its own signature.
///
/// The swap outcome rule holds: only a send that provably never reached the
/// chain is [`crate::chains::solana::Error::NotSent`]. Every other outcome
/// names the signature, as the landed signature or as an
/// [`crate::chains::ExecutionFailure`], so a failed or unanswered send is never
/// reported as a transaction that did nothing. `last_valid_block_height` is
/// the last block the transaction's blockhash is valid for.
pub async fn send_and_settle_signed(
    transaction: &Transaction,
    last_valid_block_height: u64,
) -> crate::chains::solana::Result<Signature> {
    send_and_settle_signed_on(
        chain_access(),
        transaction,
        last_valid_block_height,
        SIGNED_TRANSACTION_TIMEOUT,
    )
    .await
}

async fn send_and_settle_signed_on<N: SwapNode>(
    node: &N,
    transaction: &Transaction,
    last_valid_block_height: u64,
    timeout: Duration,
) -> crate::chains::solana::Result<Signature> {
    let transaction = VersionedTransaction::from(transaction.clone());
    let (signature, settled) =
        send_and_settle(node, &transaction, Some(last_valid_block_height), timeout)
            .await
            .map_err(crate::chains::solana::Error::NotSent)?;
    Ok(landed(signature, settled)?)
}

#[cfg(test)]
pub(crate) mod scripted_tests;

#[cfg(test)]
mod tests;
