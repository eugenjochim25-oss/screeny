// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Background service for the migration screener.
//!
//! It owns three long-lived jobs:
//!   * periodic manager ticks (RPC curve refresh, enrichment, evaluation)
//!   * the keyless PumpPortal `subscribeMigration` stream (just-migrated)
//!   * the optional Dexploit stream (almost-graduating + graduated) when an
//!     API key is configured.
//!
//! Discovery network loops reconnect with backoff. All state lives in the
//! manager; this module only feeds events into it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio_tungstenite::tungstenite::Message;

use super::manager::{self, MigrationManager};
use crate::logger::{self, LogTag};
use crate::services::{Service, ServiceHealth, ServiceMetrics};
use crate::utils::{check_shutdown_or_delay, run_or_shutdown};

const PUMP_PORTAL_WS: &str = "wss://pumpportal.fun/api/data";
const DEXPLOIT_WS: &str = "wss://ws.dexploit.dev/ws/swaps";
const SOURCE_PUMP_PORTAL: &str = "pump_portal";
const SOURCE_DEXPLOIT: &str = "dexploit";

pub struct MigrationService {
    operations: Arc<AtomicU64>,
    errors: Arc<AtomicU64>,
}

impl MigrationService {
    pub fn new() -> Self {
        Self {
            operations: Arc::new(AtomicU64::new(0)),
            errors: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl Default for MigrationService {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Service for MigrationService {
    fn name(&self) -> &'static str {
        "migration"
    }

    fn priority(&self) -> i32 {
        // After the generic token/filter pipeline and before the webserver.
        95
    }

    fn dependencies(&self) -> Vec<&'static str> {
        Vec::new()
    }

    fn is_enabled(&self) -> bool {
        // Migration discovery does not need a wallet, just like Explore Mode.
        crate::global::is_explore_or_full()
    }

    async fn initialize(&mut self) -> crate::Result<()> {
        let _ = manager::manager();
        Ok(())
    }

    async fn start(
        &mut self,
        shutdown: Arc<tokio::sync::Notify>,
        monitor: tokio_metrics::TaskMonitor,
    ) -> crate::Result<Vec<tokio::task::JoinHandle<()>>> {
        let manager = manager::manager();
        let settings = manager.settings();
        let mut handles = Vec::new();

        {
            let manager = Arc::clone(&manager);
            let shutdown = Arc::clone(&shutdown);
            let operations = Arc::clone(&self.operations);
            let errors = Arc::clone(&self.errors);
            handles.push(tokio::spawn(monitor.instrument(async move {
                run_tick_loop(manager, shutdown, operations, errors).await;
            })));
        }

        if settings.discovery.pump_portal_enabled {
            let manager = Arc::clone(&manager);
            let shutdown = Arc::clone(&shutdown);
            let operations = Arc::clone(&self.operations);
            let errors = Arc::clone(&self.errors);
            handles.push(tokio::spawn(async move {
                run_pump_portal_loop(manager, shutdown, operations, errors).await;
            }));
        }

        if !settings.discovery.dexploit_api_key.is_empty() {
            let manager = Arc::clone(&manager);
            let shutdown = Arc::clone(&shutdown);
            let operations = Arc::clone(&self.operations);
            let errors = Arc::clone(&self.errors);
            let api_key = settings.discovery.dexploit_api_key.clone();
            handles.push(tokio::spawn(async move {
                run_dexploit_loop(manager, api_key, shutdown, operations, errors).await;
            }));
        }

        Ok(handles)
    }

    async fn health(&self) -> ServiceHealth {
        ServiceHealth::Healthy
    }

    async fn metrics(&self) -> ServiceMetrics {
        let mut metrics = ServiceMetrics::default();
        metrics.operations_total = self.operations.load(Ordering::Relaxed);
        metrics.errors_total = self.errors.load(Ordering::Relaxed);
        metrics
    }
}

async fn run_tick_loop(
    manager: Arc<MigrationManager>,
    shutdown: Arc<tokio::sync::Notify>,
    operations: Arc<AtomicU64>,
    _errors: Arc<AtomicU64>,
) {
    // Run once immediately so the dashboard is populated from the persisted
    // history and any configured discovery source without waiting a full cycle.
    loop {
        match run_or_shutdown(&shutdown, manager.tick()).await {
            None => return,
            Some(()) => {
                operations.fetch_add(1, Ordering::Relaxed);
            }
        }
        let interval = Duration::from_secs(manager.settings().runtime.refresh_interval_secs.max(1));
        if check_shutdown_or_delay(&shutdown, interval).await {
            return;
        }
    }
}

fn next_backoff(attempt: u32) -> Duration {
    let secs = 2u64.saturating_pow(attempt.min(5)).min(30);
    Duration::from_secs(secs)
}

async fn run_pump_portal_loop(
    manager: Arc<MigrationManager>,
    shutdown: Arc<tokio::sync::Notify>,
    operations: Arc<AtomicU64>,
    errors: Arc<AtomicU64>,
) {
    let mut attempt = 0u32;
    loop {
        manager.set_source(SOURCE_PUMP_PORTAL, false, "Verbinde mit PumpPortal");
        let connected = run_or_shutdown(&shutdown, crate::net::connect_ws(PUMP_PORTAL_WS)).await;
        let stream = match connected {
            None => return,
            Some(Ok(stream)) => stream,
            Some(Err(error)) => {
                errors.fetch_add(1, Ordering::Relaxed);
                manager.set_source(SOURCE_PUMP_PORTAL, false, &format!("Verbindung fehlgeschlagen: {error}"));
                if check_shutdown_or_delay(&shutdown, next_backoff(attempt)).await {
                    return;
                }
                attempt = attempt.saturating_add(1);
                continue;
            }
        };
        attempt = 0;
        let (mut sink, mut source) = stream.split();
        // subscribeMigration drives the graduation feed. subscribeNewToken is
        // the early signal used only for lightweight creator-balance sampling;
        // it lets us build pre-graduation dev history long before 85 % curve
        // progress instead of starting when the token is already about to
        // graduate.
        let mut subscribed = true;
        for subscription in [
            r#"{"method":"subscribeMigration"}"#,
            r#"{"method":"subscribeNewToken"}"#,
        ] {
            if sink.send(Message::Text(subscription.into())).await.is_err() {
                subscribed = false;
                break;
            }
        }
        if !subscribed {
            errors.fetch_add(1, Ordering::Relaxed);
            manager.set_source(
                SOURCE_PUMP_PORTAL,
                false,
                "subscribeMigration/subscribeNewToken konnte nicht gesendet werden",
            );
            if check_shutdown_or_delay(&shutdown, Duration::from_secs(2)).await {
                return;
            }
            continue;
        }
        manager.set_source(
            SOURCE_PUMP_PORTAL,
            true,
            "Für Migrations- und neue Token-Events abonniert",
        );

        let mut ping = tokio::time::interval(Duration::from_secs(25));
        ping.tick().await;
        loop {
            tokio::select! {
                _ = shutdown.notified() => return,
                _ = ping.tick() => {
                    if sink.send(Message::Ping(Vec::new().into())).await.is_err() {
                        break;
                    }
                }
                message = source.next() => {
                    match message {
                        Some(Ok(Message::Text(text))) => {
                            if let Some(event) = parse_migration_event(&text) {
                                manager.ingest_migrating(
                                    &event.mint,
                                    SOURCE_PUMP_PORTAL,
                                    Some(event.ts),
                                );
                                operations.fetch_add(1, Ordering::Relaxed);
                            } else if let Some(event) = parse_new_token_event(&text) {
                                // Creation events are not dashboard candidates.
                                // They only start a lightweight dev-balance
                                // watch that is sampled by the regular tick.
                                manager.ingest_early_token(
                                    &event.mint,
                                    event.creator.as_deref(),
                                    Some(event.created_at),
                                );
                                operations.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            let _ = sink.send(Message::Pong(payload)).await;
                        }
                        Some(Ok(Message::Close(_))) | None => break,
                        Some(Ok(_)) => {}
                        Some(Err(error)) => {
                            errors.fetch_add(1, Ordering::Relaxed);
                            logger::warning(
                                LogTag::Other("migration".into()),
                                &format!("PumpPortal stream error: {error}"),
                            );
                            break;
                        }
                    }
                }
            }
        }
        manager.set_source(SOURCE_PUMP_PORTAL, false, "Stream getrennt; verbinde erneut");
        if check_shutdown_or_delay(&shutdown, Duration::from_secs(3)).await {
            return;
        }
    }
}

struct MigrationEvent {
    mint: String,
    ts: i64,
}

/// PumpPortal create frame used for early dev tracking. `traderPublicKey` is
/// the creator/initial buyer of the new launch.
struct EarlyTokenEvent {
    mint: String,
    creator: Option<String>,
    created_at: i64,
}

/// PumpPortal migration frame: `{"signature":"...","mint":"...","txType":"migrate","pool":"pump-amm"}`.
fn parse_migration_event(text: &str) -> Option<MigrationEvent> {
    let value: Value = serde_json::from_str(text).ok()?;
    let tx_type = value.get("txType").and_then(Value::as_str).unwrap_or_default();
    if tx_type != "migrate" {
        return None;
    }
    let mint = value.get("mint").and_then(Value::as_str)?.trim().to_owned();
    if mint.is_empty() {
        return None;
    }
    Some(MigrationEvent {
        mint,
        ts: chrono::Utc::now().timestamp(),
    })
}

/// Parse a PumpPortal new-token create frame. The documented payload looks
/// like `{"mint":"...","traderPublicKey":"...","txType":"create", ...}`.
/// A `blockTime`/`created_at` field is used when present; otherwise receipt
/// time is a good approximation for a live stream.
fn parse_new_token_event(text: &str) -> Option<EarlyTokenEvent> {
    let value: Value = serde_json::from_str(text).ok()?;
    let tx_type = value.get("txType").and_then(Value::as_str).unwrap_or_default();
    if tx_type != "create" {
        return None;
    }
    let mint = value.get("mint").and_then(Value::as_str)?.trim().to_owned();
    if mint.is_empty() {
        return None;
    }
    let creator = value
        .get("traderPublicKey")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let created_at = value
        .get("blockTime")
        .and_then(Value::as_i64)
        .or_else(|| value.get("created_at").and_then(Value::as_i64))
        .unwrap_or_else(|| chrono::Utc::now().timestamp());
    Some(EarlyTokenEvent {
        mint,
        creator,
        created_at,
    })
}

async fn run_dexploit_loop(
    manager: Arc<MigrationManager>,
    api_key: String,
    shutdown: Arc<tokio::sync::Notify>,
    operations: Arc<AtomicU64>,
    errors: Arc<AtomicU64>,
) {
    let client = crate::net::client();
    let mut seeded = false;
    let mut attempt = 0u32;

    loop {
        if !seeded {
            manager.set_source(SOURCE_DEXPLOIT, false, "Lade aktuelle Graduating-/Graduated-Listen");
            let graduating = run_or_shutdown(
                &shutdown,
                super::sources::fetch_dexploit_list(&client, &api_key, false),
            )
            .await;
            let Some(graduating) = graduating else { return };
            let graduated = run_or_shutdown(
                &shutdown,
                super::sources::fetch_dexploit_list(&client, &api_key, true),
            )
            .await;
            let Some(graduated) = graduated else { return };
            match (graduating, graduated) {
                (Ok(graduating), Ok(graduated)) => {
                    let count = graduating.len() + graduated.len();
                    manager.ingest_dexploit_rows(&graduating, false);
                    manager.ingest_dexploit_rows(&graduated, true);
                    operations.fetch_add(count as u64, Ordering::Relaxed);
                    seeded = true;
                }
                (graduating, graduated) => {
                    errors.fetch_add(1, Ordering::Relaxed);
                    let message = graduating.err().or(graduated.err()).unwrap_or_default();
                    manager.set_source(SOURCE_DEXPLOIT, false, &format!("REST-Seed fehlgeschlagen: {message}"));
                }
            }
        }

        manager.set_source(SOURCE_DEXPLOIT, false, "Verbinde mit Dexploit");
        let url = format!("{DEXPLOIT_WS}?api_key={api_key}");
        let connected = run_or_shutdown(&shutdown, crate::net::connect_ws(&url)).await;
        let stream = match connected {
            None => return,
            Some(Ok(stream)) => stream,
            Some(Err(error)) => {
                errors.fetch_add(1, Ordering::Relaxed);
                manager.set_source(SOURCE_DEXPLOIT, false, &format!("Verbindung fehlgeschlagen: {error}"));
                if check_shutdown_or_delay(&shutdown, next_backoff(attempt)).await {
                    return;
                }
                attempt = attempt.saturating_add(1);
                continue;
            }
        };
        attempt = 0;
        let (mut sink, mut source) = stream.split();
        let joined = async {
            sink.send(Message::Text(r#"{"type":"join","room":"graduating"}"#.into())).await?;
            sink.send(Message::Text(r#"{"type":"join","room":"graduated"}"#.into())).await?;
            Ok::<(), tokio_tungstenite::tungstenite::Error>(())
        }
        .await;
        if joined.is_err() {
            errors.fetch_add(1, Ordering::Relaxed);
            manager.set_source(SOURCE_DEXPLOIT, false, "Erkennungsräume konnten nicht betreten werden");
            if check_shutdown_or_delay(&shutdown, Duration::from_secs(2)).await {
                return;
            }
            continue;
        }
        manager.set_source(
            SOURCE_DEXPLOIT,
            true,
            "Für Graduating- und Graduated-Räume abonniert",
        );

        let mut ping = tokio::time::interval(Duration::from_secs(25));
        ping.tick().await;
        loop {
            tokio::select! {
                _ = shutdown.notified() => return,
                _ = ping.tick() => {
                    if sink.send(Message::Text(r#"{"type":"ping"}"#.into())).await.is_err() {
                        break;
                    }
                }
                message = source.next() => {
                    match message {
                        Some(Ok(Message::Text(text))) => {
                            if handle_dexploit_frame(&manager, &text) {
                                operations.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            let _ = sink.send(Message::Pong(payload)).await;
                        }
                        Some(Ok(Message::Close(_))) | None => break,
                        Some(Ok(_)) => {}
                        Some(Err(error)) => {
                            errors.fetch_add(1, Ordering::Relaxed);
                            logger::warning(
                                LogTag::Other("migration".into()),
                                &format!("Dexploit stream error: {error}"),
                            );
                            break;
                        }
                    }
                }
            }
        }
        manager.set_source(SOURCE_DEXPLOIT, false, "Stream getrennt; verbinde erneut");
        if check_shutdown_or_delay(&shutdown, Duration::from_secs(5)).await {
            return;
        }
    }
}

/// Handle one Dexploit WebSocket frame. Returns true if it was an actionable
/// discovery event.
///
/// The documented frames are `{"type":"message","room":"graduating","data":{...}}`
/// and the equivalent `graduated` frame. Data payload field names are parsed
/// defensively because the discovery rooms are newer than the REST endpoints.
fn handle_dexploit_frame(manager: &Arc<MigrationManager>, text: &str) -> bool {
    let value: Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(_) => return false,
    };
    match value.get("type").and_then(Value::as_str) {
        Some("message") => {}
        Some("error") => {
            logger::warning(
                LogTag::Other("migration".into()),
                &format!("Dexploit stream error frame: {text}"),
            );
            return false;
        }
        _ => return false,
    }
    let room = value.get("room").and_then(Value::as_str).unwrap_or_default();
    let data = value.get("data").unwrap_or(&Value::Null);
    let Some(mint) = data.get("mint").and_then(Value::as_str) else { return false };
    let mint = mint.trim();
    if mint.is_empty() {
        return false;
    }
    let ts = data
        .get("ts")
        .or_else(|| data.get("timestamp"))
        .and_then(ts_to_secs)
        .unwrap_or_else(|| chrono::Utc::now().timestamp());

    match room {
        "graduating" | "completing" => {
            let progress = data.get("bonding_pct").and_then(number_f64).map(|pct| {
                // The live room documents bonding_pct as 0..1; REST uses 0..100.
                if pct <= 1.0 { pct * 100.0 } else { pct }.clamp(0.0, 100.0)
            });
            manager.ingest_graduating(mint, SOURCE_DEXPLOIT, progress);
            true
        }
        "graduated" | "migrated" => {
            let pool = data
                .get("new_pool")
                .or_else(|| data.get("pool"))
                .and_then(Value::as_str);
            manager.ingest_just_migrated(mint, SOURCE_DEXPLOIT, Some(ts), pool);
            true
        }
        _ => false,
    }
}

fn number_f64(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|text| text.parse::<f64>().ok()))
}

fn ts_to_secs(value: &Value) -> Option<i64> {
    let raw = value
        .as_i64()
        .or_else(|| value.as_f64().map(|number| number as i64))?;
    Some(if raw > 10_000_000_000 { raw / 1000 } else { raw })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pump_portal_new_token_frames() {
        let event = parse_new_token_event(
            r#"{"mint":"Mint222","traderPublicKey":"Creator111","txType":"create","blockTime":1700000000}"#,
        )
        .expect("new token event");
        assert_eq!(event.mint, "Mint222");
        assert_eq!(event.creator.as_deref(), Some("Creator111"));
        assert_eq!(event.created_at, 1_700_000_000);
        assert!(parse_new_token_event(r#"{"mint":"Mint222","txType":"migrate"}"#).is_none());
    }

    #[test]
    fn parses_pump_portal_migration_frames() {
        let event = parse_migration_event(
            r#"{"signature":"sig","mint":"Mint111","txType":"migrate","pool":"pump-amm"}"#,
        )
        .expect("migration event");
        assert_eq!(event.mint, "Mint111");
        assert!(parse_migration_event(r#"{"mint":"Mint111","txType":"create"}"#).is_none());
    }

    #[test]
    fn normalises_dexploit_timestamps() {
        assert_eq!(ts_to_secs(&serde_json::json!(1_700_000_000)), Some(1_700_000_000));
        assert_eq!(ts_to_secs(&serde_json::json!(1_700_000_000_000i64)), Some(1_700_000_000));
        assert_eq!(number_f64(&serde_json::json!("0.95")), Some(0.95));
    }
}
