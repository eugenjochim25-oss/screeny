// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Token filtering service — delegates to background workers for refresh and cleanup.
//!
//! This service acts as a thin wrapper that:
//! - Spawns background workers from `crate::filtering::background`
//! - Tracks metrics (operations, errors)
//! - Provides health checks via snapshot age

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;

use crate::logger::{self, LogTag};
use crate::services::{Service, ServiceHealth, ServiceMetrics};

pub struct FilteringService {
    operations: Arc<AtomicU64>,
    errors: Arc<AtomicU64>,
}

impl FilteringService {
    pub fn new() -> Self {
        Self {
            operations: Arc::new(AtomicU64::new(0)),
            errors: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl Default for FilteringService {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Service for FilteringService {
    fn name(&self) -> &'static str {
        "filtering"
    }

    fn priority(&self) -> i32 {
        90
    }

    fn dependencies(&self) -> Vec<&'static str> {
        // Note: tokens service handles all token data including store, discovery, and security
        vec!["tokens", "pools"]
    }

    fn is_enabled(&self) -> bool {
        // Explore tier: filtering applies to the discovered token list and needs no
        // wallet/RPC, so it runs in full mode OR Explore Mode. The declared
        // pools dependency is an ordering hint and is filtered out when disabled.
        crate::global::is_explore_or_full()
    }

    async fn initialize(&mut self) -> crate::Result<()> {
        // Don't refresh during init - it blocks startup for 20+ seconds with 11k tokens
        // The background task will do the first refresh immediately after start
        Ok(())
    }

    async fn start(
        &mut self,
        _shutdown: Arc<tokio::sync::Notify>,
        _monitor: tokio_metrics::TaskMonitor,
    ) -> crate::Result<Vec<tokio::task::JoinHandle<()>>> {
        // MIGRATION-ONLY MODE
        // -------------------
        // The generic ScreenerBot filtering pipeline (Meta -> Symbols ->
        // OnChain -> Market -> Rugcheck -> LLM) and all of its old strategies
        // (new pairs, early sniping, generic market filters, ...) are disabled.
        // The migration screener has its own filter engine and background
        // service (`crate::migration`).
        //
        // The service object itself stays registered because other services
        // declare `"filtering"` as a dependency (Auto Trader, copy trading,
        // LLM analysis, pool pricing). Returning no tasks keeps their startup
        // ordering intact without running the legacy evaluation loops.
        logger::info(
            LogTag::Filtering,
            "Legacy generic filtering is disabled in migration-only mode",
        );
        Ok(Vec::new())
    }

    async fn stop(&mut self) -> crate::Result<()> {
        Ok(())
    }

    async fn health(&self) -> ServiceHealth {
        // The legacy pipeline is intentionally disabled, so a missing/old
        // snapshot is expected and is not a health problem.
        ServiceHealth::Healthy
    }

    async fn metrics(&self) -> ServiceMetrics {
        let mut metrics = ServiceMetrics::default();
        metrics.operations_total = self.operations.load(Ordering::Relaxed);
        metrics.errors_total = self.errors.load(Ordering::Relaxed);
        metrics
    }
}
