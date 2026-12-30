// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Helius Sender: the regional, dual-route HTTP submission endpoint.
//!
//! Sender is not a normal RPC. It accepts a fully signed transaction over plain
//! HTTP, fans it out to both the Staked Transaction Infrastructure and the
//! regular Jito path, and answers with the transaction's signature without
//! waiting for a slot. That makes it the last hop of the copy path: everything
//! before it must already be built and signed.
//!
//! # What a Sender transaction must carry
//!
//! * a compute-unit limit and price (the priority fee),
//! * a transfer of at least [`MIN_TIP_LAMPORTS`] to one of the ten Sender tip
//!   accounts (a random one per transaction spreads load and avoids a single
//!   hot account),
//! * no preflight: `skipPreflight` and `maxRetries: 0`, because a copy that is
//!   about to be stale must not wait for a node to simulate it.
//!
//! `?swqos_only=true` lowers the tip floor to [`MIN_SWQOS_TIP_LAMPORTS`] but
//! routes only through the staked path.

use std::fmt;
use std::future::Future;
use std::str::FromStr;
use std::time::Duration;

use base64::Engine;
use serde_json::{json, Value};
use tokio::sync::watch;

use crate::chains::solana::solana_compute_budget_interface::ComputeBudgetInstruction;
use crate::chains::solana::solana_sdk::{
    instruction::Instruction, pubkey::Pubkey, transaction::VersionedTransaction,
};
use crate::chains::solana::solana_system_interface;
use crate::logger::{self, LogTag};

use super::telemetry::LiveSlotState;

/// The ten Helius Sender tip accounts, one of which every transaction pays.
pub const TIP_ACCOUNTS: [&str; 10] = [
    "4ACfpUFoaSD9bfPdeu6DBt89gB6ENTeHBXCAi87NhDEE",
    "D2L6yPZ2FmmmTKPgzaMKdhu6EWZcTpLy1Vhx8uvZe7NZ",
    "9bnz4RShgq1hAnLnZbP8kbgBg1kEmcJBYQq3gQbmnSta",
    "5VY91ws6B2hMmBFRsXkoAAdsPHBJwRfBht4DXox3xkwn",
    "2nyhqdwKcJZR2vcqCyrYsaPVdAnFoJjiksCXJ7hfEYgD",
    "2q5pghRs6arqVjRvT5gfgWfWcHWmw1ZuCzphgd5KfWGJ",
    "wyvPkWjVZz1M8fHQnMMCDTQDbkManefNNhweYk5WkcF",
    "3KCKozbAaF75qEU33jtzozcJ29yJuaLJTy2jFdzUY8bT",
    "4vieeGHPYPG2MmyPRcYjdiDmmhN3ww7hsFNap8pVN3Ey",
    "4TQLFNWK8AovT1gFvda5jfw2oJeRMKEmw7aH6MGBJ3or",
];

/// Sender's minimum tip under the default dual route (0.001 SOL).
pub const MIN_TIP_LAMPORTS: u64 = 1_000_000;

/// The tip a copy pays by default (0.003 SOL).
///
/// The minimum buys inclusion when the slot is uncontested; most copy
/// situations are not. Three times the floor is the default, and
/// [`MIN_TIP_LAMPORTS`] stays the floor a smaller budget may go down to.
pub const DEFAULT_TIP_LAMPORTS: u64 = 3_000_000;

/// Sender's lower minimum tip when `swqos_only` is requested (0.000005 SOL).
pub const MIN_SWQOS_TIP_LAMPORTS: u64 = 5_000;

/// The lowest total priority fee a copy transaction may carry.
///
/// Sender itself does not enforce a floor; the network's fee market does. A
/// transaction below this against a contested slot is a donation to the leader,
/// so the builder refuses it instead of submitting a copy that cannot land.
pub const MIN_PRIORITY_FEE_LAMPORTS: u64 = 5_000;

/// One of Sender's seven regional endpoints. Frankfurt is the EU default and
/// the lowest-latency region for a European host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SenderRegion {
    /// Frankfurt, Germany.
    #[default]
    Fra,
    /// Amsterdam, Netherlands.
    Ams,
    /// London, United Kingdom.
    Lon,
    /// Newark, United States.
    Ewr,
    /// Salt Lake City, United States.
    Slc,
    /// Singapore.
    Sgp,
    /// Tokyo, Japan.
    Tyo,
}

impl SenderRegion {
    /// Every region, in the order the config lists them.
    pub const ALL: [SenderRegion; 7] = [
        SenderRegion::Fra,
        SenderRegion::Ams,
        SenderRegion::Lon,
        SenderRegion::Ewr,
        SenderRegion::Slc,
        SenderRegion::Sgp,
        SenderRegion::Tyo,
    ];

    /// The config/URL identifier of the region.
    pub fn id(self) -> &'static str {
        match self {
            Self::Fra => "fra",
            Self::Ams => "ams",
            Self::Lon => "lon",
            Self::Ewr => "ewr",
            Self::Slc => "slc",
            Self::Sgp => "sgp",
            Self::Tyo => "tyo",
        }
    }

    /// Parse a config value, case-insensitively.
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|region| region.id().eq_ignore_ascii_case(id.trim()))
    }

    /// The region's Sender host.
    pub fn host(self) -> String {
        format!("{}-sender.helius-rpc.com", self.id())
    }

    /// The full submit URL, including query parameters Sender requires.
    pub fn endpoint_url(self, api_key: &str, mev_protect: bool, swqos_only: bool) -> String {
        let mut url = format!("http://{}/fast?api-key={}", self.host(), api_key);
        if mev_protect {
            url.push_str("&mev-protect=true");
        }
        if swqos_only {
            url.push_str("&swqos_only=true");
        }
        url
    }

    /// The keep-alive URL that warms the region's TCP/TLS path.
    pub fn ping_url(self) -> String {
        format!("http://{}/ping", self.host())
    }
}

impl fmt::Display for SenderRegion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

/// Everything the Sender client needs to build and submit a transaction.
#[derive(Clone)]
pub struct SenderConfig {
    /// The Helius API key.
    pub api_key: String,
    /// The region to submit through.
    pub region: SenderRegion,
    /// Whether to ask Sender for MEV protection.
    pub mev_protect: bool,
    /// Whether to use the staked-only route (lower tip floor).
    pub swqos_only: bool,
    /// The tip paid to Sender, in lamports.
    pub tip_lamports: u64,
    /// The compute-unit limit every copy transaction requests.
    pub compute_unit_limit: u32,
    /// The compute-unit price, in micro-lamports.
    pub compute_unit_price: u64,
    /// How long to wait before re-sending identical bytes.
    pub rebroadcast_interval: Duration,
    /// How many times to submit one transaction in total.
    pub max_attempts: u8,
}

impl Default for SenderConfig {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            region: SenderRegion::Fra,
            mev_protect: false,
            swqos_only: false,
            tip_lamports: DEFAULT_TIP_LAMPORTS,
            compute_unit_limit: 200_000,
            compute_unit_price: 50_000,
            rebroadcast_interval: Duration::from_millis(400),
            max_attempts: 2,
        }
    }
}

impl fmt::Debug for SenderConfig {
    /// Renders like the derived implementation, with the API key masked: a
    /// configuration that reaches a log line must not carry the key with it.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SenderConfig")
            .field("api_key", &"***")
            .field("region", &self.region)
            .field("mev_protect", &self.mev_protect)
            .field("swqos_only", &self.swqos_only)
            .field("tip_lamports", &self.tip_lamports)
            .field("compute_unit_limit", &self.compute_unit_limit)
            .field("compute_unit_price", &self.compute_unit_price)
            .field("rebroadcast_interval", &self.rebroadcast_interval)
            .field("max_attempts", &self.max_attempts)
            .finish()
    }
}

impl SenderConfig {
    /// The lowest tip this configuration accepts.
    pub fn minimum_tip(&self) -> u64 {
        if self.swqos_only {
            MIN_SWQOS_TIP_LAMPORTS
        } else {
            MIN_TIP_LAMPORTS
        }
    }

    /// The total priority fee a transaction with this limit and price pays.
    pub fn priority_fee_lamports(&self) -> u64 {
        u64::from(self.compute_unit_limit)
            .saturating_mul(self.compute_unit_price)
            .div_ceil(1_000_000)
    }

    /// Reject a configuration Sender would refuse or that cannot land.
    pub fn validate(&self) -> Result<(), SenderError> {
        if self.api_key.trim().is_empty() {
            return Err(SenderError::InvalidConfig(
                "the Helius API key is empty".to_owned(),
            ));
        }
        if self.tip_lamports < self.minimum_tip() {
            return Err(SenderError::InvalidConfig(format!(
                "the tip of {} lamports is below Sender's {} lamport minimum",
                self.tip_lamports,
                self.minimum_tip()
            )));
        }
        if self.priority_fee_lamports() < MIN_PRIORITY_FEE_LAMPORTS {
            return Err(SenderError::InvalidConfig(format!(
                "the priority fee of {} lamports is below the {} lamport floor",
                self.priority_fee_lamports(),
                MIN_PRIORITY_FEE_LAMPORTS
            )));
        }
        if self.compute_unit_limit
            > crate::chains::solana::swaps::direct::compute::MAX_COMPUTE_UNITS
        {
            return Err(SenderError::InvalidConfig(format!(
                "the compute-unit limit of {} exceeds the runtime ceiling",
                self.compute_unit_limit
            )));
        }
        if !(1..=5).contains(&self.max_attempts) {
            return Err(SenderError::InvalidConfig(format!(
                "max_attempts must be between 1 and 5, got {}",
                self.max_attempts
            )));
        }
        Ok(())
    }
}

/// Why a Sender submission did not produce a signature.
#[derive(Clone, PartialEq, Eq)]
pub enum SenderError {
    /// The configuration cannot produce an acceptable transaction.
    InvalidConfig(String),
    /// The request never reached Sender.
    Request(String),
    /// Sender answered with an error.
    Rejected {
        /// HTTP status.
        status: u16,
        /// Error body, bounded.
        body: String,
    },
    /// Sender's answer carried no usable signature.
    Malformed(String),
    /// No submission attempt produced a signature.
    Exhausted {
        /// Attempts made.
        attempts: u8,
        /// The last failure.
        last: String,
    },
}

impl fmt::Display for SenderError {
    /// Every text an error carries is rendered with the API key taken out. A
    /// request failure names the URL it failed on and that URL carries the key
    /// in its query; redacting here rather than at each construction site means
    /// no variant can be built with a key in it and shown anyway.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(detail) => {
                write!(f, "invalid Sender configuration: {}", redact_api_key(detail))
            }
            Self::Request(detail) => {
                write!(f, "Sender request failed: {}", redact_api_key(detail))
            }
            Self::Rejected { status, body } => write!(
                f,
                "Sender rejected the transaction (HTTP {status}): {}",
                redact_api_key(body)
            ),
            Self::Malformed(detail) => write!(
                f,
                "Sender answered without a signature: {}",
                redact_api_key(detail)
            ),
            Self::Exhausted { attempts, last } => write!(
                f,
                "Sender did not accept the transaction in {attempts} attempts: {}",
                redact_api_key(last)
            ),
        }
    }
}

impl fmt::Debug for SenderError {
    /// Renders like [`fmt::Display`]: a log line written with `{:?}` is shown
    /// to the operator exactly like one written with `{}`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for SenderError {}

/// A prepared Sender submission client.
#[derive(Debug, Clone)]
pub struct HeliusSenderClient {
    http: reqwest::Client,
    config: SenderConfig,
}

impl HeliusSenderClient {
    /// Build a client with keep-alive, `TCP_NODELAY` and a short request timeout.
    ///
    /// The timeout is deliberately short: a copy transaction that Sender has not
    /// accepted within a couple of seconds is stale, and waiting longer only
    /// delays the rebroadcast that might still land.
    pub fn new(config: SenderConfig) -> Result<Self, SenderError> {
        let http = crate::net::client_builder()
            .tcp_nodelay(true)
            .pool_idle_timeout(Duration::from_secs(90))
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|e| SenderError::Request(format!("cannot build the HTTP client: {e}")))?;
        Ok(Self { http, config })
    }

    /// The configuration in use.
    pub fn config(&self) -> &SenderConfig {
        &self.config
    }

    /// The URL transactions are submitted to.
    pub fn endpoint_url(&self) -> String {
        self.config.region.endpoint_url(
            &self.config.api_key,
            self.config.mev_protect,
            self.config.swqos_only,
        )
    }

    /// The mandatory leading instructions for a Sender transaction.
    ///
    /// Order is fixed: compute limit, compute price, then the tip transfer. The
    /// tip account is chosen at random per transaction.
    pub fn sender_instructions(&self, payer: &Pubkey) -> Result<Vec<Instruction>, SenderError> {
        self.config.validate()?;
        let index = usize::from(rand::random::<u8>()) % TIP_ACCOUNTS.len();
        self.instructions_for_tip(payer, index)
    }

    /// The tip transfer alone, to a tip account chosen at random.
    ///
    /// For a transaction that carries its own compute budget: on-chain the first
    /// limit and the first price win, so the Sender's budget is left out and
    /// only the tip is taken from its instructions.
    pub fn tip_instruction(&self, payer: &Pubkey) -> Result<Instruction, SenderError> {
        self.config.validate()?;
        let index = usize::from(rand::random::<u8>()) % TIP_ACCOUNTS.len();
        self.tip_instruction_at(payer, index)
    }

    /// [`Self::sender_instructions`] with a deterministic tip account, for tests.
    pub fn instructions_for_tip(
        &self,
        payer: &Pubkey,
        tip_index: usize,
    ) -> Result<Vec<Instruction>, SenderError> {
        Ok(vec![
            ComputeBudgetInstruction::set_compute_unit_limit(self.config.compute_unit_limit),
            ComputeBudgetInstruction::set_compute_unit_price(self.config.compute_unit_price),
            self.tip_instruction_at(payer, tip_index)?,
        ])
    }

    /// The tip transfer to the `tip_index`-th tip account.
    fn tip_instruction_at(
        &self,
        payer: &Pubkey,
        tip_index: usize,
    ) -> Result<Instruction, SenderError> {
        let tip_account = TIP_ACCOUNTS
            .get(tip_index)
            .ok_or_else(|| SenderError::InvalidConfig("tip index out of range".to_owned()))?;
        let tip_pubkey = Pubkey::from_str(tip_account)
            .map_err(|e| SenderError::InvalidConfig(format!("bad tip account: {e}")))?;
        Ok(solana_system_interface::instruction::transfer(
            payer,
            &tip_pubkey,
            self.config.tip_lamports,
        ))
    }

    /// Submit `transaction` and return its base58 signature.
    pub async fn send(&self, transaction: &VersionedTransaction) -> Result<String, SenderError> {
        let wire = bincode::serialize(transaction)
            .map_err(|e| SenderError::Request(format!("transaction does not serialize: {e}")))?;
        let encoded = base64::engine::general_purpose::STANDARD.encode(wire);
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "sendTransaction",
            "params": [
                encoded,
                { "encoding": "base64", "skipPreflight": true, "maxRetries": 0 },
            ],
        });

        let response = self
            .http
            .post(self.endpoint_url())
            .json(&body)
            .send()
            .await
            .map_err(|error| SenderError::Request(error.to_string()))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| SenderError::Request(format!("cannot read the answer: {e}")))?;

        if !status.is_success() {
            return Err(SenderError::Rejected {
                status: status.as_u16(),
                body: bounded(&text),
            });
        }
        let value: Value = serde_json::from_str(&text)
            .map_err(|e| SenderError::Malformed(format!("answer is not JSON: {e}")))?;
        if let Some(error) = value.get("error") {
            return Err(SenderError::Rejected {
                status: status.as_u16(),
                body: bounded(&error.to_string()),
            });
        }
        value
            .get("result")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .ok_or_else(|| SenderError::Malformed("answer carries no signature".to_owned()))
    }

    /// Submit `transaction`, re-sending identical bytes until one attempt is
    /// accepted or the attempt budget is spent.
    ///
    /// Re-sending the SAME bytes is always safe: the signature is identical, so
    /// a duplicate either lands once or is rejected as already processed. A
    /// rebuild with a fresh blockhash is the caller's job, because only the
    /// caller knows how to rebuild the swap.
    pub async fn send_with_rebroadcast(
        &self,
        transaction: &VersionedTransaction,
    ) -> Result<String, SenderError> {
        self.send_with_limit(transaction, self.config.max_attempts)
            .await
    }

    /// Submit `transaction` with an explicit attempt budget.
    ///
    /// A sell that cannot land strands a position, so it is given more attempts
    /// than a buy even when the configured budget is smaller. The attempts are
    /// spaced by the fixed rebroadcast interval.
    pub async fn send_with_limit(
        &self,
        transaction: &VersionedTransaction,
        attempts: u8,
    ) -> Result<String, SenderError> {
        self.send_attempts(transaction, attempts, None).await
    }

    /// [`Self::send_with_limit`] with the attempts paced by the slot clock.
    ///
    /// A repeat belongs into the next slot: until the bank of the slot in hand
    /// is frozen, a repeat of the same bytes only reaches the leader who
    /// already has the transaction. So the next attempt waits for the next
    /// bank's creation, which usually comes before the interval would, and
    /// never waits longer than the interval when no slot event arrives.
    pub async fn send_with_limit_on(
        &self,
        transaction: &VersionedTransaction,
        attempts: u8,
        live_slots: &LiveSlotState,
    ) -> Result<String, SenderError> {
        self.send_attempts(transaction, attempts, Some(live_slots))
            .await
    }

    async fn send_attempts(
        &self,
        transaction: &VersionedTransaction,
        attempts: u8,
        live_slots: Option<&LiveSlotState>,
    ) -> Result<String, SenderError> {
        let attempts = attempts.max(1);
        let mut last = String::new();
        for attempt in 0..attempts {
            match self.send(transaction).await {
                Ok(signature) => return Ok(signature),
                Err(error) => last = error.to_string(),
            }
            if attempt + 1 < attempts {
                self.rebroadcast_wait(live_slots).await;
            }
        }
        Err(SenderError::Exhausted { attempts, last })
    }

    /// Wait until the next attempt is due: the next bank's creation when a
    /// slot clock is at hand, else the configured interval.
    async fn rebroadcast_wait(&self, live_slots: Option<&LiveSlotState>) {
        let Some(live_slots) = live_slots else {
            tokio::time::sleep(self.config.rebroadcast_interval).await;
            return;
        };
        tokio::select! {
            _ = live_slots.wait_for_bank_created_after(live_slots.current_slot()) => {}
            _ = tokio::time::sleep(self.config.rebroadcast_interval) => {}
        }
    }

    /// Warm the region's connection with one `GET /ping`.
    pub async fn ping(&self) -> Result<(), SenderError> {
        let response = self
            .http
            .get(self.config.region.ping_url())
            .send()
            .await
            .map_err(|error| SenderError::Request(error.to_string()))?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(SenderError::Rejected {
                status: response.status().as_u16(),
                body: "ping rejected".to_owned(),
            })
        }
    }

    /// Keep the region's connection warm until `shutdown` flips.
    ///
    /// Sender closes idle connections; a copy that arrives on a cold path pays
    /// the TLS handshake on the critical path. Pinging every
    /// `warm_interval` keeps the pool populated.
    pub async fn warm_loop(self, warm_interval: Duration, shutdown: watch::Receiver<bool>) {
        keep_warm(warm_interval, shutdown, &self.config.region.to_string(), || self.ping()).await
    }
}

/// The loop behind [`HeliusSenderClient::warm_loop`]: `ping` runs at once and
/// then on every `warm_interval`, until `shutdown` flips to `true`.
///
/// A stop signalled before the loop first runs ends it without a ping.
async fn keep_warm<F, Fut>(
    warm_interval: Duration,
    mut shutdown: watch::Receiver<bool>,
    label: &str,
    mut ping: F,
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(), SenderError>>,
{
    let mut ticker = tokio::time::interval(warm_interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        // The stop is polled before the ticker, so a stack that is already
        // stopped sends no last ping on its way down.
        tokio::select! {
            biased;
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
            _ = ticker.tick() => {
                if let Err(error) = ping().await {
                    logger::debug(
                        LogTag::Websocket,
                        &format!("Sender warm-up ping failed for {label}: {error}"),
                    );
                }
            }
        }
    }
}

/// Bound an error body so a hostile or verbose answer cannot fill the log.
fn bounded(text: &str) -> String {
    const LIMIT: usize = 300;
    if text.len() <= LIMIT {
        return text.to_owned();
    }
    let mut end = LIMIT;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

/// Replace the value of every `api-key=` query parameter with `***`.
///
/// A transport failure is rendered with the URL it failed on, and the Sender
/// URL carries the API key in its query. Every text a [`SenderError`] renders
/// passes through here, so no log line, typed error or copy reason can carry
/// the key.
fn redact_api_key(text: &str) -> String {
    const PARAMETER: &str = "api-key=";
    let mut redacted = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(PARAMETER) {
        let (head, tail) = rest.split_at(at + PARAMETER.len());
        let value_end = tail
            .find(|c: char| {
                matches!(c, '&' | '"' | '\'' | ')' | ']' | '<' | '>') || c.is_whitespace()
            })
            .unwrap_or(tail.len());
        redacted.push_str(head);
        redacted.push_str("***");
        rest = &tail[value_end..];
    }
    redacted.push_str(rest);
    redacted
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::super::frame::{SlotFrame, SlotStatus};
    use super::super::telemetry::LiveSlotState;

    fn config() -> SenderConfig {
        SenderConfig {
            api_key: "test-key".to_owned(),
            ..SenderConfig::default()
        }
    }

    /// A ping double that counts its calls instead of sending one.
    fn counting_ping(
        pings: Arc<AtomicUsize>,
    ) -> impl Fn() -> std::future::Ready<Result<(), SenderError>> {
        move || {
            pings.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Ok(()))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_warm_loop_pings_at_once_then_every_interval() {
        let (stop_tx, stop_rx) = watch::channel(false);
        let pings = Arc::new(AtomicUsize::new(0));
        let started = tokio::time::Instant::now();
        let warm = tokio::spawn(keep_warm(
            Duration::from_secs(30),
            stop_rx,
            "test-region",
            counting_ping(Arc::clone(&pings)),
        ));

        // The path is warm before the first copy can arrive, not an interval later.
        tokio::task::yield_now().await;
        assert_eq!(pings.load(Ordering::SeqCst), 1);
        assert_eq!(started.elapsed(), Duration::ZERO);

        tokio::time::advance(Duration::from_secs(29)).await;
        assert_eq!(
            pings.load(Ordering::SeqCst),
            1,
            "no ping before the interval has passed"
        );

        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(started.elapsed(), Duration::from_secs(30));
        assert_eq!(pings.load(Ordering::SeqCst), 2);

        // The stack stops: the loop ends with it and pings no more.
        stop_tx.send(true).expect("the warm loop is listening");
        tokio::time::timeout(Duration::from_secs(600), warm)
            .await
            .expect("the stack's stop signal ends the warm loop")
            .expect("the warm loop is not cancelled");

        tokio::time::advance(Duration::from_secs(600)).await;
        assert_eq!(pings.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_signalled_before_the_loop_runs_ends_it_without_a_ping() {
        // One run of the race is decided by chance, so the loop is asked
        // often enough that a loop which may ping first cannot pass by luck.
        for _ in 0..16 {
            let (stop_tx, stop_rx) = watch::channel(false);
            let pings = Arc::new(AtomicUsize::new(0));
            stop_tx.send(true).expect("the warm loop is listening");
            let warm = tokio::spawn(keep_warm(
                Duration::from_secs(30),
                stop_rx,
                "test-region",
                counting_ping(Arc::clone(&pings)),
            ));
            tokio::time::timeout(Duration::from_secs(600), warm)
                .await
                .expect("the stack's stop signal ends the warm loop")
                .expect("the warm loop is not cancelled");
            assert_eq!(
                pings.load(Ordering::SeqCst),
                0,
                "a stack that is already stopped warms nothing"
            );
        }
    }

    #[test]
    fn every_region_builds_its_own_host_and_url() {
        assert_eq!(SenderRegion::Fra.host(), "fra-sender.helius-rpc.com");
        assert_eq!(SenderRegion::Tyo.host(), "tyo-sender.helius-rpc.com");
        let url = SenderRegion::Fra.endpoint_url("k", false, false);
        assert_eq!(url, "http://fra-sender.helius-rpc.com/fast?api-key=k");
        assert!(SenderRegion::Fra
            .endpoint_url("k", true, false)
            .contains("mev-protect=true"));
        assert!(SenderRegion::Fra
            .endpoint_url("k", false, true)
            .contains("swqos_only=true"));
        assert_eq!(
            SenderRegion::Fra.ping_url(),
            "http://fra-sender.helius-rpc.com/ping"
        );
    }

    #[test]
    fn regions_parse_case_insensitively_and_default_to_frankfurt() {
        assert_eq!(SenderRegion::from_id("FRA"), Some(SenderRegion::Fra));
        assert_eq!(SenderRegion::from_id(" ams "), Some(SenderRegion::Ams));
        assert_eq!(SenderRegion::from_id("xyz"), None);
        assert_eq!(SenderRegion::default(), SenderRegion::Fra);
        assert_eq!(SenderRegion::ALL.len(), 7);
    }

    #[test]
    fn all_ten_tip_accounts_are_valid_pubkeys() {
        for account in TIP_ACCOUNTS {
            assert!(
                Pubkey::from_str(account).is_ok(),
                "tip account {account} does not parse"
            );
        }
    }

    #[test]
    fn the_sender_instructions_lead_with_compute_budget_then_the_tip() {
        let client = HeliusSenderClient::new(config()).expect("client");
        let payer = Pubkey::new_unique();
        let instructions = client
            .instructions_for_tip(&payer, 3)
            .expect("instructions");
        assert_eq!(instructions.len(), 3);
        assert_eq!(
            instructions[0].data[0], 2,
            "SetComputeUnitLimit discriminator"
        );
        assert_eq!(
            instructions[1].data[0], 3,
            "SetComputeUnitPrice discriminator"
        );

        let tip = &instructions[2];
        let expected = Pubkey::from_str(TIP_ACCOUNTS[3]).unwrap();
        assert_eq!(tip.program_id, solana_system_interface::program::ID);
        assert_eq!(tip.accounts[0].pubkey, payer);
        assert_eq!(tip.accounts[1].pubkey, expected);
        assert!(!tip.accounts[1].is_signer);
        // System transfer instruction data: u32 discriminator 2 then u64 lamports.
        assert_eq!(&tip.data[..4], &2u32.to_le_bytes());
        assert_eq!(
            u64::from_le_bytes(tip.data[4..12].try_into().unwrap()),
            client.config().tip_lamports
        );
    }

    #[test]
    fn an_out_of_range_tip_index_is_refused() {
        let client = HeliusSenderClient::new(config()).expect("client");
        assert!(client
            .instructions_for_tip(&Pubkey::new_unique(), TIP_ACCOUNTS.len())
            .is_err());
    }

    #[test]
    fn a_tip_below_the_sender_minimum_is_refused() {
        let mut config = config();
        config.tip_lamports = MIN_TIP_LAMPORTS - 1;
        assert!(matches!(
            config.validate(),
            Err(SenderError::InvalidConfig(_))
        ));

        config.tip_lamports = MIN_TIP_LAMPORTS;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn swqos_only_lowers_the_tip_floor() {
        let mut config = config();
        config.swqos_only = true;
        config.tip_lamports = MIN_SWQOS_TIP_LAMPORTS;
        assert!(config.validate().is_ok());

        config.tip_lamports = MIN_SWQOS_TIP_LAMPORTS - 1;
        assert!(config.validate().is_err());
    }

    #[test]
    fn an_empty_api_key_and_a_too_low_priority_fee_are_refused() {
        let mut config = config();
        config.api_key = "  ".to_owned();
        assert!(config.validate().is_err());

        let mut config = SenderConfig {
            api_key: "k".to_owned(),
            compute_unit_price: 1,
            ..SenderConfig::default()
        };
        config.compute_unit_limit = 100_000;
        // 100_000 x 1 micro-lamport = 0.1 lamport, rounded up to 1.
        assert!(config.priority_fee_lamports() < MIN_PRIORITY_FEE_LAMPORTS);
        assert!(config.validate().is_err());
    }

    #[test]
    fn the_default_priority_fee_clears_the_floor() {
        let config = SenderConfig {
            api_key: "k".to_owned(),
            ..SenderConfig::default()
        };
        assert!(config.priority_fee_lamports() >= MIN_PRIORITY_FEE_LAMPORTS);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn a_rejected_answer_is_reported_with_its_status_and_a_bounded_body() {
        let long = "x".repeat(1_000);
        let clipped = bounded(&long);
        assert!(clipped.len() < 320);
        assert!(clipped.ends_with("..."));
        assert_eq!(bounded("short"), "short");
    }

    #[test]
    fn the_endpoint_url_carries_the_key_and_the_flags_together() {
        let client = HeliusSenderClient::new(SenderConfig {
            api_key: "abc".to_owned(),
            mev_protect: true,
            swqos_only: true,
            ..SenderConfig::default()
        })
        .expect("client");
        let url = client.endpoint_url();
        assert!(url.starts_with("http://fra-sender.helius-rpc.com/fast?api-key=abc"));
        assert!(url.contains("mev-protect=true"));
        assert!(url.contains("swqos_only=true"));
    }

    #[test]
    fn the_default_tip_is_three_milli_sol() {
        assert_eq!(SenderConfig::default().tip_lamports, DEFAULT_TIP_LAMPORTS);
        assert_eq!(DEFAULT_TIP_LAMPORTS, 3_000_000);
        assert_eq!(DEFAULT_TIP_LAMPORTS, 3 * MIN_TIP_LAMPORTS);
        // The default clears the floor; only a key is missing from the bare default.
        assert!(config().validate().is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_rebroadcast_wait_ends_at_the_next_bank_created_or_at_the_interval() {
        let client = HeliusSenderClient::new(SenderConfig {
            api_key: "k".to_owned(),
            rebroadcast_interval: Duration::from_secs(60),
            ..SenderConfig::default()
        })
        .expect("client");
        let slots = Arc::new(LiveSlotState::new());
        slots.record(SlotFrame {
            slot: 300,
            status: SlotStatus::BankCreated,
        });

        // With a live slot clock the next attempt waits for the next bank, not
        // for the timer.
        let before = tokio::time::Instant::now();
        let waiting = {
            let client = client.clone();
            let waited_on = Arc::clone(&slots);
            tokio::spawn(async move {
                client.rebroadcast_wait(Some(&waited_on)).await;
            })
        };
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        slots.record(SlotFrame {
            slot: 301,
            status: SlotStatus::BankCreated,
        });
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("woken by the next bank")
            .expect("task");
        assert_eq!(slots.current_slot(), 301);
        assert_eq!(tokio::time::Instant::now(), before, "no timer ran");

        // Without one, the configured interval is the only trigger.
        let started = tokio::time::Instant::now();
        let timer_only = {
            let client = client.clone();
            tokio::spawn(async move {
                client.rebroadcast_wait(None).await;
                tokio::time::Instant::now()
            })
        };
        tokio::task::yield_now().await;
        assert!(!timer_only.is_finished());
        let done_at = timer_only.await.expect("task");
        assert_eq!(done_at - started, Duration::from_secs(60));
    }

    #[test]
    fn a_lower_tip_than_the_default_is_still_accepted_down_to_the_route_minimum() {
        let mut config = config();
        config.tip_lamports = MIN_TIP_LAMPORTS;
        assert!(config.validate().is_ok());
    }

    /// A transport failure names the URL it failed on, and that URL carries the
    /// API key in its query. Whatever a request error is rendered into — a log
    /// line, a typed error, a reason handed to the copy path — must not, through
    /// either `{}` or `{:?}`.
    #[test]
    fn a_request_error_never_carries_the_api_key() {
        let secret = "3f1c0d2e-1111-2222-3333-444455556666";
        let rendered = format!(
            "error sending request for url \
             (http://fra-sender.helius-rpc.com/fast?api-key={secret}&mev-protect=true): \
             connection refused"
        );
        let error = SenderError::Request(rendered);
        for shown in [error.to_string(), format!("{error:?}")] {
            assert!(!shown.contains(secret), "{shown}");
            assert!(shown.contains("api-key=***"), "{shown}");
            assert!(
                shown.contains("mev-protect=true"),
                "the rest of the URL survives: {shown}"
            );
        }

        assert_eq!(redact_api_key("api-key="), "api-key=***");
        assert_eq!(redact_api_key("nothing to hide"), "nothing to hide");
    }

    /// The same rule on a failure that really came back from the HTTP client,
    /// whatever its text happens to carry.
    #[tokio::test]
    async fn a_transport_failure_is_reported_without_the_key() {
        let secret = "d0c1b2a3-9999-8888-7777-666655554444";
        let error = crate::net::client_builder()
            .timeout(Duration::from_secs(2))
            .build()
            .expect("client")
            .get(format!("http://127.0.0.1:1/fast?api-key={secret}"))
            .send()
            .await
            .expect_err("nothing listens on port 1");
        let raw = error.to_string();
        assert!(
            raw.contains(secret),
            "the failure must name the URL for this test to mean anything: {raw}"
        );
        let reported = SenderError::Request(raw).to_string();
        assert!(!reported.contains(secret), "{reported}");
    }

    /// A rejected answer is shown to the operator, and a gateway that echoes
    /// the request URL into its error page would carry the key with it.
    #[test]
    fn a_rejected_answer_never_carries_the_api_key() {
        let secret = "aa11bb22-cc33-dd44-ee55-ff6677889900";
        let page = format!("<html>upstream error for /fast?api-key={secret}&swqos_only=true</html>");
        let error = SenderError::Rejected {
            status: 502,
            body: bounded(&page),
        };
        for reported in [error.to_string(), format!("{error:?}")] {
            assert!(!reported.contains(secret), "{reported}");
            assert!(reported.contains("api-key=***"), "{reported}");
        }
    }

    /// Anything that renders the configuration or the client for a log line
    /// must not render the key with it.
    #[test]
    fn the_configuration_renders_without_its_key() {
        let mut config = config();
        config.api_key = "a-real-looking-key".to_owned();
        let rendered = format!("{config:?}");
        assert!(!rendered.contains("a-real-looking-key"), "{rendered}");
        let client = HeliusSenderClient::new(config).expect("client");
        let rendered = format!("{client:?}");
        assert!(!rendered.contains("a-real-looking-key"), "{rendered}");
    }
}
