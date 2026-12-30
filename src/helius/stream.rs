// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! The detection layer: three Helius streams racing into one deduplicated queue.
//!
//! # Why three streams
//!
//! * `preconfSubscribe` is the earliest signal Helius offers: a leader has
//!   scheduled the transaction, it has not executed yet.
//! * `preprocessedSubscribe` follows the transaction through the validator's
//!   preprocessed bank, so it arrives when preconf did not deliver one (a
//!   different leader, BAM, or a missed notification).
//! * `transactionSubscribe` on LaserStream is the reconciliation path: slower,
//!   but the only stream that is guaranteed to see every landing.
//!
//! Whichever stream produces an executable intent first wins, and
//! [`SignatureDedupe`] refuses the rest once that intent has been claimed. The
//! table deliberately does not gate on "seen": a preconfirmation frame of a
//! router swap cannot be decoded, and the slower LaserStream delivery of the same
//! signature must still be allowed to trigger the copy. Speed comes from the
//! queueing discipline as much as from the streams: the receive loop NEVER awaits
//! the consumer. It parses, records and `try_send`s; a full queue drops the frame
//! and counts it. Helius disconnects a client that lets more than 4000 frames back
//! up, so a slow worker must never be able to stall the socket.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;

use super::dedupe::SignatureDedupe;
use super::frame::{self, PreconfStatus, SlotFrame, SIGNATURE_LEN};
use super::telemetry::LiveSlotState;
use crate::logger::{self, LogTag};

/// The Helius WebSocket endpoint used by the preconfirmation streams.
pub const DEFAULT_WS_ENDPOINT: &str = "wss://beta.helius-rpc.com";

/// The Helius WebSocket endpoint used by the LaserStream `transactionSubscribe`
/// stream. The preconfirmation streams live on beta; LaserStream is documented
/// on mainnet.
pub const DEFAULT_LASERSTREAM_WS_ENDPOINT: &str = "wss://mainnet.helius-rpc.com";

/// Which stream produced a signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalSource {
    /// A Helius leader preconfirmation.
    PreconfHelius,
    /// A BAM preconfirmation.
    PreconfBam,
    /// A preprocessed-bank notification.
    Preprocessed,
    /// A LaserStream transaction notification.
    LaserStream,
}

impl SignalSource {
    /// The identifier used in telemetry and logs.
    pub fn id(self) -> &'static str {
        match self {
            Self::PreconfHelius => "preconf_helius",
            Self::PreconfBam => "preconf_bam",
            Self::Preprocessed => "preprocessed",
            Self::LaserStream => "laserstream_ws",
        }
    }

    /// The source a preconf status byte implies, when the frame is copyable.
    pub fn from_preconf_status(status: PreconfStatus) -> Option<Self> {
        match status {
            PreconfStatus::HeliusSuccess => Some(Self::PreconfHelius),
            PreconfStatus::BamPreconf => Some(Self::PreconfBam),
            PreconfStatus::Failed | PreconfStatus::Unknown(_) => None,
        }
    }
}

/// One transaction observed on a stream, ready for the copy worker.
#[derive(Debug, Clone)]
pub struct CopySignal {
    /// Which stream reported it first.
    pub source: SignalSource,
    /// The slot the transaction is scheduled in, when the stream reports it.
    pub slot: Option<u64>,
    /// The transaction's index inside that slot, when reported.
    pub tx_index: Option<u64>,
    /// The transaction's leading signature.
    pub signature: [u8; SIGNATURE_LEN],
    /// The raw wire transaction.
    pub wire: Vec<u8>,
    /// When the frame arrived.
    pub received_at: Instant,
    /// The preconf status byte, when the frame carried one.
    pub status: Option<PreconfStatus>,
    /// The transaction meta, present only on the reconciliation stream. It is what
    /// lets a router/CPI swap be copied even though its top-level instructions do
    /// not name the swapped mint.
    pub meta: Option<TxMeta>,
}

/// One token balance entry from a transaction's `meta`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenBalance {
    /// The mint the account holds.
    pub mint: String,
    /// The wallet that owns the token account, when reported.
    pub owner: Option<String>,
    /// The raw token amount, in the mint's base units.
    pub amount: u64,
}

/// The subset of a transaction's `meta` the copy path reads.
///
/// The lamport balances are deliberately not carried: they are indexed by the
/// message's account-key position, which the notification does not repeat, so
/// they cannot be attributed to a wallet without re-deriving the message. The
/// token balances carry the wallet as `owner`, which is what the router fallback
/// needs to learn *which* mint moved and in which direction.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TxMeta {
    /// The failure, when the transaction failed on-chain.
    pub err: Option<String>,
    /// Token balances before the transaction.
    pub pre_token_balances: Vec<TokenBalance>,
    /// Token balances after the transaction.
    pub post_token_balances: Vec<TokenBalance>,
}

/// Configuration for the three-stream race.
#[derive(Debug, Clone)]
pub struct IngestConfig {
    /// The Helius API key.
    pub api_key: String,
    /// The wallets whose transactions are copied.
    pub wallets: Vec<String>,
    /// Whether BAM preconfirmations may trigger a copy.
    pub allow_bam: bool,
    /// The bounded queue size between the receive loops and the worker.
    pub channel_capacity: usize,
    /// How long a signature stays remembered.
    pub dedupe_ttl: Duration,
    /// How many signatures the dedupe table may hold.
    pub dedupe_capacity: usize,
    /// The WebSocket endpoint; [`DEFAULT_WS_ENDPOINT`] unless overridden.
    pub ws_endpoint: String,
    /// The LaserStream WebSocket endpoint;
    /// [`DEFAULT_LASERSTREAM_WS_ENDPOINT`] unless overridden.
    pub laserstream_ws_endpoint: String,
    /// The keepalive interval. Helius drops a silent socket after 10 minutes, so
    /// this is far below that by default.
    pub ping_interval: Duration,
    /// Whether to open the preconfirmation stream.
    pub preconf_enabled: bool,
    /// Whether to open the preprocessed-bank stream.
    pub preprocessed_enabled: bool,
    /// Whether to open the LaserStream reconciliation stream.
    pub laserstream_enabled: bool,
    /// Whether to ask `preconfSubscribe` for the slot lifecycle events
    /// (`bank_created` / `bank_frozen`). They only come with the `helius`
    /// source, so the request is dropped when that source is not included.
    pub include_slot_status: bool,
}

impl Default for IngestConfig {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            wallets: Vec::new(),
            allow_bam: true,
            channel_capacity: 4_096,
            dedupe_ttl: Duration::from_secs(120),
            dedupe_capacity: 8_192,
            ws_endpoint: DEFAULT_WS_ENDPOINT.to_owned(),
            laserstream_ws_endpoint: DEFAULT_LASERSTREAM_WS_ENDPOINT.to_owned(),
            ping_interval: Duration::from_secs(30),
            preconf_enabled: true,
            preprocessed_enabled: true,
            laserstream_enabled: true,
            include_slot_status: true,
        }
    }
}

impl IngestConfig {
    /// The authenticated WebSocket URL shared by the preconfirmation streams.
    ///
    /// The slash before the query is mandatory. Without it the URI has an
    /// empty path, tungstenite writes `GET ?api-key=... HTTP/1.1` (not a valid
    /// origin-form request target), and Helius answers HTTP 400 before the
    /// handshake ever reaches the subscription logic.
    pub fn url(&self) -> String {
        self.url_for(&self.ws_endpoint)
    }

    /// The authenticated WebSocket URL of the LaserStream gateway.
    pub fn laserstream_url(&self) -> String {
        self.url_for(&self.laserstream_ws_endpoint)
    }

    /// The endpoint the stream `kind` opens: LaserStream has its own gateway,
    /// the preconfirmation streams share [`Self::ws_endpoint`].
    pub fn endpoint_for(&self, kind: &str) -> String {
        match kind {
            "laserstream" => self.laserstream_url(),
            _ => self.url(),
        }
    }

    fn url_for(&self, endpoint: &str) -> String {
        format!(
            "{}/?api-key={}",
            endpoint_base(endpoint),
            api_key_value(&self.api_key)
        )
    }

    /// Reject a configuration the streams cannot run with.
    pub fn validate(&self) -> Result<(), String> {
        let api_key = api_key_value(&self.api_key);
        if api_key.is_empty() {
            return Err("the Helius API key is empty".to_owned());
        }
        if api_key.chars().any(char::is_whitespace) {
            return Err(
                "the Helius API key contains whitespace; paste only the key itself".to_owned(),
            );
        }
        if self.wallets.is_empty() {
            return Err("no wallet to watch: signerInclude would be empty".to_owned());
        }
        if self.channel_capacity == 0 {
            return Err("the signal queue needs a non-zero capacity".to_owned());
        }
        if !self.preconf_enabled && !self.preprocessed_enabled && !self.laserstream_enabled {
            return Err("no stream is enabled: nothing would be watched".to_owned());
        }
        Ok(())
    }

    /// The streams to open, each with the subscription it sends: only those the
    /// configuration enables.
    pub fn enabled_streams(&self) -> Vec<(&'static str, String)> {
        let mut streams = Vec::with_capacity(3);
        if self.preconf_enabled {
            streams.push(("preconf", self.preconf_payload()));
        }
        if self.preprocessed_enabled {
            streams.push(("preprocessed", self.preprocessed_payload()));
        }
        if self.laserstream_enabled {
            streams.push(("laserstream", self.laserstream_payload()));
        }
        streams
    }

    /// The `preconfSubscribe` parameters: every watched wallet in ONE
    /// subscription, because Helius charges a 300-credit slot minimum per
    /// subscription and one per wallet would multiply that cost.
    pub fn preconf_payload(&self) -> String {
        let include_source: Vec<&str> = if self.allow_bam {
            vec!["helius", "bam"]
        } else {
            vec!["helius"]
        };
        // Slot lifecycle events are a Helius-only field; asking another source
        // for them is not defined. The field is sent only when it is on, so a
        // subscription that does not want the events names nothing it ignores.
        let include_slot_status = self.include_slot_status && include_source.contains(&"helius");
        let mut params = json!({
            "includeSource": include_source,
            "signerInclude": self.wallets,
            "failed": false,
        });
        if include_slot_status {
            params["includeSlotStatus"] = Value::Bool(true);
        }
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "preconfSubscribe",
            "params": [params],
        })
        .to_string()
    }

    /// The `preprocessedSubscribe` parameters, keyed on the wallets' accounts.
    pub fn preprocessed_payload(&self) -> String {
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "preprocessedSubscribe",
            "params": [{
                "accountInclude": self.wallets,
                "failed": false,
            }],
        })
        .to_string()
    }

    /// The LaserStream `transactionSubscribe` parameters.
    pub fn laserstream_payload(&self) -> String {
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "transactionSubscribe",
            "params": [
                {
                    "accountInclude": self.wallets,
                    "failed": false,
                },
                {
                    "commitment": "processed",
                    "maxSupportedTransactionVersion": 1,
                },
            ],
        })
        .to_string()
    }
}

/// The bare `wss://host` base of an endpoint: surrounding whitespace trimmed,
/// a pasted query (`?api-key=...`) dropped, and no trailing slash.
fn endpoint_base(endpoint: &str) -> &str {
    endpoint
        .trim()
        .split('?')
        .next()
        .unwrap_or("")
        .trim_end_matches('/')
}

/// The key itself: surrounding whitespace trimmed, and a value pasted as a
/// whole URL or a bare `api-key=...` fragment reduced to the key.
fn api_key_value(api_key: &str) -> &str {
    let api_key = api_key.trim();
    match api_key.split_once("api-key=") {
        Some((_, rest)) => rest.split('&').next().unwrap_or(rest),
        None => api_key,
    }
}

/// What a running race handed back.
pub struct Ingest {
    /// The deduplicated signal queue. Dropped frames are counted in
    /// [`Self::dropped`].
    pub signals: mpsc::Receiver<CopySignal>,
    /// The live slot clock the streams feed: the slot lifecycle events and
    /// every slot a transaction frame reports. The kill switch reads it.
    pub live_slots: Arc<LiveSlotState>,
    /// Frames dropped because the queue was full.
    pub dropped: Arc<AtomicU64>,
    /// Frames received per source, keyed by [`SignalSource::id`].
    pub received: Arc<std::sync::Mutex<std::collections::HashMap<&'static str, u64>>>,
    /// The signature table the streams record into, shared with the consumer.
    pub dedupe: Arc<SignatureDedupe>,
    shutdown: watch::Sender<bool>,
}

impl Ingest {
    /// Stop every stream and wait for the tasks to notice.
    pub fn shutdown(&self) {
        let _ = self.shutdown.send(true);
    }
}

impl Drop for Ingest {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Start the three streams and return handle plus the shared dedupe table.
///
/// The tasks run until the returned [`Ingest`] is dropped or
/// [`Ingest::shutdown`] is called. `live_slots` is the clock the slot lifecycle
/// events and the transaction frames feed; pass the clock the consumer reads,
/// so both see the same slot.
pub fn spawn(
    config: IngestConfig,
    live_slots: Arc<LiveSlotState>,
) -> Result<(Ingest, Arc<SignatureDedupe>), String> {
    let dedupe = Arc::new(SignatureDedupe::new(
        config.dedupe_ttl,
        config.dedupe_capacity,
    ));
    let ingest = spawn_with_dedupe(config, live_slots, Arc::clone(&dedupe))?;
    Ok((ingest, dedupe))
}

/// Start the three streams over a signature table the caller already holds.
///
/// The table must be the one the consumer claims from: the streams record every
/// frame they decode into it, and the consumer's [`SignatureDedupe::claim`] is
/// what keeps three deliveries of one transaction from becoming three copies.
/// A table of its own for the streams would make those two facts strangers.
pub fn spawn_with_dedupe(
    config: IngestConfig,
    live_slots: Arc<LiveSlotState>,
    dedupe: Arc<SignatureDedupe>,
) -> Result<Ingest, String> {
    config.validate()?;
    let (signal_tx, signal_rx) = mpsc::channel(config.channel_capacity);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let dropped = Arc::new(AtomicU64::new(0));
    let received = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));

    for (kind, payload) in config.enabled_streams() {
        let shutdown = shutdown_rx.clone();
        let signal_tx = signal_tx.clone();
        let dedupe = Arc::clone(&dedupe);
        let live_slots = Arc::clone(&live_slots);
        let dropped = Arc::clone(&dropped);
        let received = Arc::clone(&received);
        let endpoint = config.endpoint_for(kind);
        let ping_interval = config.ping_interval;
        let allow_bam = config.allow_bam;
        let wallets = config.wallets.len();
        tokio::spawn(async move {
            run_stream(
                kind,
                endpoint,
                payload,
                ping_interval,
                allow_bam,
                wallets,
                shutdown,
                signal_tx,
                dedupe,
                live_slots,
                dropped,
                received,
            )
            .await;
        });
    }

    Ok(Ingest {
        signals: signal_rx,
        live_slots,
        dropped,
        received,
        dedupe,
        shutdown: shutdown_tx,
    })
}

/// Reconnect backoff in seconds: 1, 2, 4, 8, 16, 32, capped at 30.
fn reconnect_delay(attempt: u32) -> Duration {
    Duration::from_secs(2u64.saturating_pow(attempt.min(5)).clamp(1, 30))
}

/// The one line a connected stream is announced with: which stream it is, and
/// how many wallets its subscription names. The count is what tells an operator
/// whether a copy task's target was in the subscription at all.
fn stream_connected_line(kind: &str, wallets: usize) -> String {
    format!("Helius {kind} stream connected wallets={wallets}")
}

#[allow(clippy::too_many_arguments)]
async fn run_stream(
    kind: &'static str,
    endpoint: String,
    subscribe_payload: String,
    ping_interval: Duration,
    allow_bam: bool,
    wallets: usize,
    mut shutdown: watch::Receiver<bool>,
    signal_tx: mpsc::Sender<CopySignal>,
    dedupe: Arc<SignatureDedupe>,
    live_slots: Arc<LiveSlotState>,
    dropped: Arc<AtomicU64>,
    received: Arc<std::sync::Mutex<std::collections::HashMap<&'static str, u64>>>,
) {
    let mut attempt = 0u32;
    loop {
        if *shutdown.borrow() {
            return;
        }

        let stream = match crate::net::connect_ws(&endpoint).await {
            Ok(stream) => stream,
            Err(error) => {
                logger::warning(
                    LogTag::Websocket,
                    &format!(
                        "Helius {kind} connect failed against {}: {error}",
                        logger::redact_url(&endpoint)
                    ),
                );
                if sleep_or_shutdown(reconnect_delay(attempt), &mut shutdown).await {
                    return;
                }
                attempt = attempt.saturating_add(1);
                continue;
            }
        };
        attempt = 0;
        logger::info(
            LogTag::Websocket,
            &stream_connected_line(kind, wallets),
        );

        if read_stream(
            kind,
            stream,
            &subscribe_payload,
            ping_interval,
            allow_bam,
            &mut shutdown,
            &signal_tx,
            &dedupe,
            &live_slots,
            &dropped,
            &received,
        )
        .await
        {
            return;
        }

        logger::warning(
            LogTag::Websocket,
            &format!("Helius {kind} stream disconnected"),
        );
        if sleep_or_shutdown(reconnect_delay(attempt), &mut shutdown).await {
            return;
        }
        attempt = attempt.saturating_add(1);
    }
}

#[allow(clippy::too_many_arguments)]
async fn read_stream(
    kind: &'static str,
    stream: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    subscribe_payload: &str,
    ping_interval: Duration,
    allow_bam: bool,
    shutdown: &mut watch::Receiver<bool>,
    signal_tx: &mpsc::Sender<CopySignal>,
    dedupe: &Arc<SignatureDedupe>,
    live_slots: &Arc<LiveSlotState>,
    dropped: &Arc<AtomicU64>,
    received: &Arc<std::sync::Mutex<std::collections::HashMap<&'static str, u64>>>,
) -> bool {
    // Split the socket so the keepalive ping and the receive loop never fight
    // over one mutable borrow, and so a stalled `send` cannot stall reads.
    let (mut sink, mut source) = stream.split();
    if let Err(error) = sink
        .send(Message::Text(subscribe_payload.to_owned().into()))
        .await
    {
        logger::warning(
            LogTag::Websocket,
            &format!("Helius {kind} subscribe failed: {error}"),
        );
        return false;
    }

    let mut ping = tokio::time::interval(ping_interval);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The first tick fires immediately; burn it so the socket is not pinged
    // before the subscription is even acknowledged.
    ping.tick().await;

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                return true;
            }
            _ = ping.tick() => {
                if sink.send(Message::Ping(Vec::new().into())).await.is_err() {
                    return false;
                }
            }
            message = source.next() => {
                match message {
                    Some(Ok(Message::Binary(bytes))) => {
                        // A slot lifecycle frame is no transaction: it only
                        // moves the clock the kill switch and the rebroadcasts
                        // read.
                        if record_slot_status(live_slots, &bytes).is_some() {
                            continue;
                        }
                        if let Some(signal) = decode_signal(kind, &bytes, allow_bam) {
                            forward_signal(
                                signal, signal_tx, dedupe, live_slots, dropped, received,
                            );
                        }
                    }
                    Some(Ok(Message::Text(text))) => {
                        if let Some(signal) = handle_text(kind, &text, allow_bam) {
                            forward_signal(
                                signal, signal_tx, dedupe, live_slots, dropped, received,
                            );
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if sink.send(Message::Pong(payload)).await.is_err() {
                            return false;
                        }
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => {}
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return false,
                }
            }
        }
    }
}

/// Push a signal onto the consumer queue, whatever stream or frame encoding
/// produced it.
fn forward_signal(
    signal: CopySignal,
    signal_tx: &mpsc::Sender<CopySignal>,
    dedupe: &Arc<SignatureDedupe>,
    live_slots: &Arc<LiveSlotState>,
    dropped: &Arc<AtomicU64>,
    received: &Arc<std::sync::Mutex<std::collections::HashMap<&'static str, u64>>>,
) {
    record_received(received, signal.source.id());
    // Every frame is forwarded. Gating on the signature here would be wrong:
    // the fastest stream carries no `meta`, so a router swap arrives undecodable
    // and must not shadow the later LaserStream delivery that can be decoded.
    // The consumer claims the signature once it actually has an executable
    // intent.
    dedupe.record_attempt(signal.signature);
    if let Some(slot) = signal.slot {
        live_slots.observe_slot(slot);
    }
    // Never await the consumer here. A full queue means the worker is behind,
    // and blocking the socket for it would get the connection dropped.
    if signal_tx.try_send(signal).is_err() {
        dropped.fetch_add(1, Ordering::Relaxed);
    }
}

fn record_received(
    received: &Arc<std::sync::Mutex<std::collections::HashMap<&'static str, u64>>>,
    source: &'static str,
) {
    if let Ok(mut counts) = received.lock() {
        *counts.entry(source).or_insert(0) += 1;
    }
}

/// Feed a slot lifecycle frame to the live slot clock, and return it.
///
/// `None` for every other frame. Only the preconfirmation stream sends these;
/// the other streams run the same check because it costs one comparison.
pub fn record_slot_status(live_slots: &LiveSlotState, bytes: &[u8]) -> Option<SlotFrame> {
    let frame = frame::SlotFrame::parse(bytes).ok()?;
    live_slots.record(frame);
    Some(frame)
}

/// Decode one binary notification according to the stream that produced it.
pub fn decode_signal(kind: &str, bytes: &[u8], allow_bam: bool) -> Option<CopySignal> {
    let received_at = Instant::now();
    match kind {
        "preconf" => {
            let frame = frame::PreconfFrame::parse(bytes).ok()?;
            if !frame.status.is_copyable(allow_bam) {
                return None;
            }
            let source = SignalSource::from_preconf_status(frame.status)?;
            let signature = frame.signature().ok()?;
            Some(CopySignal {
                source,
                slot: Some(frame.slot),
                tx_index: Some(frame.tx_index),
                signature,
                wire: frame.wire.to_vec(),
                received_at,
                status: Some(frame.status),
                meta: None,
            })
        }
        "preprocessed" => {
            // `preprocessedSubscribe` frames the wire behind a 73-byte prefix
            // that names the slot and the leading signature (Helius docs). A
            // bare wire can still slip through after a reconnect, so `detect`
            // stays as the fallback.
            if let Ok(frame) = frame::PreprocessedFrame::parse(bytes) {
                return Some(CopySignal {
                    source: SignalSource::Preprocessed,
                    slot: Some(frame.slot),
                    tx_index: None,
                    signature: frame.signature,
                    wire: frame.wire.to_vec(),
                    received_at,
                    status: None,
                    meta: None,
                });
            }
            let detected = frame::detect(bytes).ok()?;
            let signature = detected.signature().ok()?;
            Some(CopySignal {
                source: SignalSource::Preprocessed,
                slot: None,
                tx_index: None,
                signature,
                wire: detected.wire().to_vec(),
                received_at,
                status: None,
                meta: None,
            })
        }
        "laserstream" => {
            let value: Value = serde_json::from_slice(bytes).ok()?;
            let result = value.pointer("/params/result")?;
            let signature_b64 = signature_from_notification(result)?;
            let signature = base64_decode(&signature_b64)?;
            let signature: [u8; SIGNATURE_LEN] = signature.try_into().ok()?;
            let wire = wire_from_notification(result)?;
            // The wire is optional here: the signature alone is enough to race
            // and deduplicate, and the worker can fetch nothing it needs later.
            Some(CopySignal {
                source: SignalSource::LaserStream,
                slot: None,
                tx_index: None,
                signature,
                wire,
                received_at,
                status: None,
                meta: meta_from_notification(result),
            })
        }
        _ => None,
    }
}

/// Turn a text frame into a signal when it carries one.
///
/// `preconfSubscribe` and `preprocessedSubscribe` answer in text only to
/// acknowledge or report an error. `transactionSubscribe` (LaserStream) sends
/// its `transactionNotification` frames as JSON text, so those go through the
/// same decoder the binary frames use.
fn handle_text(kind: &str, text: &str, allow_bam: bool) -> Option<CopySignal> {
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        if let Some(error) = value.get("error") {
            logger::warning(
                LogTag::Websocket,
                &format!("Helius {kind} stream error: {error}"),
            );
        }
    }
    if kind == "laserstream" {
        return decode_signal(kind, text.as_bytes(), allow_bam);
    }
    None
}

/// A LaserStream notification's signature, which Helius sends either as a
/// base64 string or as the first element of a `[signature, wire]` array.
fn signature_from_notification(result: &Value) -> Option<String> {
    let signature = result.get("signature")?;
    if let Some(text) = signature.as_str() {
        return Some(text.to_owned());
    }
    signature
        .as_array()?
        .first()?
        .as_str()
        .map(ToOwned::to_owned)
}

/// A LaserStream notification's wire transaction, when the payload carries one.
fn wire_from_notification(result: &Value) -> Option<Vec<u8>> {
    let transaction = result.get("transaction")?;
    if let Some(text) = transaction.as_str() {
        return base64_decode(text);
    }
    if let Some(array) = transaction.as_array() {
        return array
            .get(1)
            .and_then(|value| value.as_str())
            .and_then(base64_decode);
    }
    transaction
        .get("transaction")
        .and_then(|value| value.as_str())
        .and_then(base64_decode)
}

/// The transaction `meta` of a LaserStream notification.
///
/// The endpoint nests it under `transaction.meta`, but a flattened payload with a
/// top-level `meta` is tolerated too: the two shapes differ between the beta and
/// mainnet gateways.
pub(super) fn meta_from_notification(result: &Value) -> Option<TxMeta> {
    let meta = result
        .get("transaction")
        .and_then(|transaction| transaction.get("meta"))
        .or_else(|| result.get("meta"))?;

    let token_balances = |key: &str| -> Vec<TokenBalance> {
        meta.get(key)
            .and_then(Value::as_array)
            .map(|values| values.iter().filter_map(token_balance).collect())
            .unwrap_or_default()
    };

    let err = meta.get("err").and_then(|err| {
        if err.is_null() {
            None
        } else {
            Some(err.to_string())
        }
    });

    Some(TxMeta {
        err,
        pre_token_balances: token_balances("preTokenBalances"),
        post_token_balances: token_balances("postTokenBalances"),
    })
}

/// One `preTokenBalances`/`postTokenBalances` entry.
fn token_balance(value: &Value) -> Option<TokenBalance> {
    Some(TokenBalance {
        mint: value.get("mint")?.as_str()?.to_owned(),
        owner: value
            .get("owner")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        amount: value
            .pointer("/uiTokenAmount/amount")
            .and_then(Value::as_str)
            .and_then(|amount| amount.parse::<u64>().ok())
            .or_else(|| value.get("amount").and_then(Value::as_u64))
            .unwrap_or(0),
    })
}

fn base64_decode(encoded: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()
}

async fn sleep_or_shutdown(delay: Duration, shutdown: &mut watch::Receiver<bool>) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(delay) => false,
        _ = shutdown.changed() => *shutdown.borrow(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::helius::frame::SlotStatus;

    fn config() -> IngestConfig {
        IngestConfig {
            api_key: "key".to_owned(),
            wallets: vec!["walletA".to_owned(), "walletB".to_owned()],
            ..IngestConfig::default()
        }
    }

    fn preconf_frame(wire: &[u8], slot: u64, tx_index: u64, status: u8) -> Vec<u8> {
        let mut bytes = vec![frame::PRECONF_VERSION];
        bytes.extend_from_slice(&slot.to_le_bytes());
        bytes.extend_from_slice(&tx_index.to_le_bytes());
        bytes.push(status);
        bytes.extend_from_slice(wire);
        bytes
    }

    fn wire_transaction() -> Vec<u8> {
        use crate::chains::solana::solana_sdk::{
            hash::Hash,
            signature::{Keypair, Signer},
            transaction::{Transaction, VersionedTransaction},
        };
        let payer = Keypair::new();
        let recipient = Keypair::new().pubkey();
        let instruction = crate::chains::solana::solana_system_interface::instruction::transfer(
            &payer.pubkey(),
            &recipient,
            1,
        );
        let transaction = Transaction::new_signed_with_payer(
            &[instruction],
            Some(&payer.pubkey()),
            &[&payer],
            Hash::new_unique(),
        );
        bincode::serialize(&VersionedTransaction::from(transaction)).unwrap()
    }

    #[test]
    fn a_connected_stream_names_its_wallet_count() {
        assert_eq!(
            stream_connected_line("laserstream", 1),
            "Helius laserstream stream connected wallets=1"
        );
    }

    #[test]
    fn every_wallet_goes_into_one_preconf_subscription() {
        let payload: Value = serde_json::from_str(&config().preconf_payload()).unwrap();
        assert_eq!(payload["method"], "preconfSubscribe");
        let params = &payload["params"][0];
        assert_eq!(params["signerInclude"].as_array().unwrap().len(), 2);
        assert_eq!(params["includeSource"][0], "helius");
        assert_eq!(params["failed"], false);
    }

    #[test]
    fn bam_can_be_excluded_from_the_subscription_and_from_copyability() {
        let mut cfg = config();
        cfg.allow_bam = false;
        let payload: Value = serde_json::from_str(&cfg.preconf_payload()).unwrap();
        assert_eq!(
            payload["params"][0]["includeSource"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        let wire = wire_transaction();
        assert!(decode_signal("preconf", &preconf_frame(&wire, 1, 0, 2), false).is_none());
        assert!(decode_signal("preconf", &preconf_frame(&wire, 1, 0, 2), true).is_some());
    }

    #[test]
    fn a_preconf_binary_frame_becomes_a_helivs_signal_with_slot_and_index() {
        let wire = wire_transaction();
        let signal =
            decode_signal("preconf", &preconf_frame(&wire, 300, 7, 1), true).expect("signal");
        assert_eq!(signal.source, SignalSource::PreconfHelius);
        assert_eq!(signal.slot, Some(300));
        assert_eq!(signal.tx_index, Some(7));
        assert_eq!(signal.status, Some(PreconfStatus::HeliusSuccess));
        assert_eq!(signal.wire, wire);
    }

    #[test]
    fn a_preprocessed_binary_frame_becomes_a_signal_without_a_slot() {
        let wire = wire_transaction();
        let signal = decode_signal("preprocessed", &wire, true).expect("signal");
        assert_eq!(signal.source, SignalSource::Preprocessed);
        assert_eq!(signal.slot, None);
        assert_eq!(signal.signature, frame::wire_signature(&wire).unwrap());
    }

    /// `preprocessedSubscribe` frames a transaction as
    /// `version (u8) | slot (u64 LE) | signature (64) | wire` behind a 73-byte
    /// prefix (Helius docs). The prefix signature is authoritative and the slot
    /// is the one the transaction was observed in; reading the whole frame as a
    /// wire misreads both.
    #[test]
    fn a_preprocessed_notification_frame_becomes_a_signal_with_its_prefix_signature_and_slot() {
        let wire = wire_transaction();
        let signature = frame::wire_signature(&wire).unwrap();
        let mut bytes = vec![1u8]; // the only preprocessed schema version
        bytes.extend_from_slice(&301_234_567u64.to_le_bytes());
        bytes.extend_from_slice(&signature);
        bytes.extend_from_slice(&wire);

        let signal = decode_signal("preprocessed", &bytes, true).expect("signal");
        assert_eq!(signal.source, SignalSource::Preprocessed);
        assert_eq!(signal.slot, Some(301_234_567));
        assert_eq!(signal.signature, signature);
        assert_eq!(signal.wire, wire);
    }

    #[test]
    fn a_failed_preconf_frame_never_becomes_a_signal() {
        let wire = wire_transaction();
        assert!(decode_signal("preconf", &preconf_frame(&wire, 5, 1, 0), true).is_none());
        assert!(decode_signal("preconf", &[0xff; 4], true).is_none());
    }

    #[test]
    fn a_laserstream_notification_is_parsed_from_its_json_envelope() {
        use base64::Engine;
        let wire = wire_transaction();
        let signature = frame::wire_signature(&wire).unwrap();
        let encoded_signature = base64::engine::general_purpose::STANDARD.encode(signature);
        let encoded_wire = base64::engine::general_purpose::STANDARD.encode(&wire);
        let notification = json!({
            "jsonrpc": "2.0",
            "method": "transactionNotification",
            "params": {
                "subscription": 3,
                "result": {
                    "signature": encoded_signature,
                    "transaction": encoded_wire,
                },
            },
        });
        let bytes = serde_json::to_vec(&notification).unwrap();
        let signal = decode_signal("laserstream", &bytes, true).expect("signal");
        assert_eq!(signal.source, SignalSource::LaserStream);
        assert_eq!(signal.signature, signature);
        assert_eq!(signal.wire, wire);
    }

    #[test]
    fn a_laserstream_notification_without_a_signature_is_dropped() {
        let notification = json!({ "params": { "result": {} } });
        let bytes = serde_json::to_vec(&notification).unwrap();
        assert!(decode_signal("laserstream", &bytes, true).is_none());
    }

    /// LaserStream delivers `transactionSubscribe` notifications as JSON text
    /// frames. They used to be dropped by `handle_text`, which only knew about
    /// acknowledgements and errors, so the fallback stream never delivered.
    #[test]
    fn a_laserstream_text_notification_becomes_a_signal_instead_of_being_dropped() {
        use base64::Engine;
        let wire = wire_transaction();
        let signature = frame::wire_signature(&wire).unwrap();
        let encoded_signature = base64::engine::general_purpose::STANDARD.encode(signature);
        let encoded_wire = base64::engine::general_purpose::STANDARD.encode(&wire);
        let notification = json!({
            "jsonrpc": "2.0",
            "method": "transactionNotification",
            "params": {
                "subscription": 3,
                "result": {
                    "signature": encoded_signature,
                    "transaction": encoded_wire,
                },
            },
        });

        let signal = handle_text("laserstream", &notification.to_string(), true)
            .expect("a transactionNotification text frame is a signal");
        assert_eq!(signal.source, SignalSource::LaserStream);
        assert_eq!(signal.signature, signature);
        assert_eq!(signal.wire, wire);

        // Acknowledgements and errors carry no transaction.
        assert!(handle_text(
            "laserstream",
            r#"{"jsonrpc":"2.0","id":3,"result":3}"#,
            true
        )
        .is_none());
        assert!(handle_text(
            "preconf",
            r#"{"jsonrpc":"2.0","id":1,"result":1}"#,
            true
        )
        .is_none());
    }

    #[test]
    fn an_empty_key_or_wallet_list_is_refused() {
        let mut cfg = config();
        cfg.api_key.clear();
        assert!(cfg.validate().is_err());
        let mut cfg = config();
        cfg.wallets.clear();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn a_disabled_stream_is_not_subscribed() {
        let kinds = |cfg: &IngestConfig| -> Vec<&'static str> {
            cfg.enabled_streams().iter().map(|(kind, _)| *kind).collect()
        };
        assert_eq!(
            kinds(&config()),
            ["preconf", "preprocessed", "laserstream"]
        );

        let mut cfg = config();
        cfg.preconf_enabled = false;
        assert_eq!(kinds(&cfg), ["preprocessed", "laserstream"]);

        let mut cfg = config();
        cfg.preprocessed_enabled = false;
        assert_eq!(kinds(&cfg), ["preconf", "laserstream"]);

        let mut cfg = config();
        cfg.laserstream_enabled = false;
        assert_eq!(kinds(&cfg), ["preconf", "preprocessed"]);

        // A stack that opens nothing is refused, not started to watch no wallet.
        let mut cfg = config();
        cfg.preconf_enabled = false;
        cfg.preprocessed_enabled = false;
        cfg.laserstream_enabled = false;
        assert!(cfg.enabled_streams().is_empty());
        assert!(cfg.validate().is_err());
    }

    /// Helius rejects `GET ?api-key=... HTTP/1.1` with HTTP 400: the request
    /// target must be an origin-form path. The slash before the query is what
    /// makes it one; without it the handshake never reaches the gateway's
    /// subscription logic.
    #[test]
    fn the_url_puts_a_slash_before_the_query() {
        assert_eq!(config().url(), "wss://beta.helius-rpc.com/?api-key=key");
    }

    /// LaserStream's `transactionSubscribe` lives on the mainnet gateway; the
    /// preconfirmation streams stay on beta.
    #[test]
    fn the_laserstream_stream_opens_its_own_gateway() {
        let cfg = config();
        assert_eq!(
            cfg.endpoint_for("preconf"),
            "wss://beta.helius-rpc.com/?api-key=key"
        );
        assert_eq!(
            cfg.endpoint_for("preprocessed"),
            "wss://beta.helius-rpc.com/?api-key=key"
        );
        assert_eq!(
            cfg.endpoint_for("laserstream"),
            "wss://mainnet.helius-rpc.com/?api-key=key"
        );
    }

    /// A pasted endpoint or key is normalized instead of producing a malformed
    /// request line: the exact mistake that answered HTTP 400.
    #[test]
    fn endpoint_and_key_are_normalized_before_they_become_a_url() {
        let mut cfg = config();
        cfg.ws_endpoint = " wss://beta.helius-rpc.com/ ".to_owned();
        assert_eq!(cfg.url(), "wss://beta.helius-rpc.com/?api-key=key");

        // A whole URL pasted as the endpoint loses its query.
        let mut cfg = config();
        cfg.ws_endpoint = "wss://beta.helius-rpc.com?api-key=pasted".to_owned();
        assert_eq!(cfg.url(), "wss://beta.helius-rpc.com/?api-key=key");

        // A key with surrounding whitespace is trimmed.
        let mut cfg = config();
        cfg.api_key = "  key  \n".to_owned();
        assert_eq!(cfg.url(), "wss://beta.helius-rpc.com/?api-key=key");

        // A whole URL pasted as the key is reduced to the key itself.
        let mut cfg = config();
        cfg.api_key = "wss://beta.helius-rpc.com/?api-key=key".to_owned();
        assert_eq!(cfg.url(), "wss://beta.helius-rpc.com/?api-key=key");

        // A bare query fragment is reduced to the key itself.
        let mut cfg = config();
        cfg.api_key = "api-key=key&other=1".to_owned();
        assert_eq!(cfg.url(), "wss://beta.helius-rpc.com/?api-key=key");
    }

    /// A key with whitespace inside cannot be a UUID; it is refused with a
    /// message that names the problem instead of a handshake 400 later.
    #[test]
    fn a_key_with_inner_whitespace_is_refused() {
        let mut cfg = config();
        cfg.api_key = "key with space".to_owned();
        let error = cfg.validate().expect_err("whitespace inside a key is refused");
        assert!(error.contains("whitespace"), "{error}");
    }

    #[test]
    fn source_ids_match_the_telemetry_vocabulary() {
        assert_eq!(SignalSource::PreconfHelius.id(), "preconf_helius");
        assert_eq!(SignalSource::PreconfBam.id(), "preconf_bam");
        assert_eq!(SignalSource::Preprocessed.id(), "preprocessed");
        assert_eq!(SignalSource::LaserStream.id(), "laserstream_ws");
    }

    #[test]
    fn the_subscription_asks_for_slot_lifecycle_events_unless_switched_off() {
        let payload: Value = serde_json::from_str(&config().preconf_payload()).unwrap();
        assert_eq!(payload["params"][0]["includeSource"][0], "helius");
        assert_eq!(payload["params"][0]["includeSlotStatus"], true);

        let mut cfg = config();
        cfg.include_slot_status = false;
        let payload: Value = serde_json::from_str(&cfg.preconf_payload()).unwrap();
        assert!(payload["params"][0].get("includeSlotStatus").is_none());
    }

    #[test]
    fn a_slot_lifecycle_frame_feeds_the_live_clock_and_never_becomes_a_signal() {
        let slots = LiveSlotState::new();
        let mut created = vec![frame::SLOT_STATUS_TYPE];
        created.extend_from_slice(&301_234_567u64.to_le_bytes());
        created.push(0);
        assert!(
            decode_signal("preconf", &created, true).is_none(),
            "a slot event carries no transaction"
        );
        let recorded = record_slot_status(&slots, &created).expect("slot frame");
        assert_eq!(
            (recorded.slot, recorded.status),
            (301_234_567, SlotStatus::BankCreated)
        );
        assert_eq!(slots.current_slot(), 301_234_567);

        // A transaction frame is not a slot event.
        let wire = wire_transaction();
        assert!(record_slot_status(&slots, &preconf_frame(&wire, 5, 0, 1)).is_none());
        assert_eq!(slots.current_slot(), 301_234_567);
    }

    /// The streams and the consumer must read one clock: a clock the streams
    /// feed but the kill switch never sees would be a clock nobody reads.
    #[tokio::test]
    async fn every_stream_of_a_stack_feeds_the_one_clock_it_was_given() {
        let live_slots = Arc::new(LiveSlotState::new());
        let (ingest, _dedupe) =
            spawn(config(), Arc::clone(&live_slots)).expect("the streams start");
        assert!(
            Arc::ptr_eq(&ingest.live_slots, &live_slots),
            "the handle must carry the caller's clock, not a private one"
        );
        ingest.shutdown();
    }
}
