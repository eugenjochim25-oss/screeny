// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Migration / graduation screener.
//!
//! The module is split into four deliberately separate layers:
//!
//! * [`settings`] – the configurable thresholds (`data/migration.toml`).
//! * [`model`]    – serializable data exchanged by the engine and dashboard.
//! * [`filters`]  – a pure filter engine (no I/O, trivially testable).
//! * [`sources`]  – all external data acquisition (PumpPortal/Dexploit,
//!   DexScreener, Rugcheck and the Solana RPC).
//! * [`manager`]  – state, enrichment orchestration, statistics and persistence.
//! * [`service`]  – the background service hosting the discovery loops.
//! * [`api`]      – the read/write HTTP endpoints used by the dashboard.
//!
//! The old generic ScreenerBot filtering pipeline is disabled when this module
//! runs (see `FilteringService`) so that "migration / graduation" is the only
//! active strategy.

pub mod api;
pub mod filters;
pub mod manager;
pub mod model;
pub mod service;
pub mod settings;
pub mod sources;
