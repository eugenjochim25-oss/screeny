// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Helius copy-trading stack: streams, caches, Sender and the copy fast path.

use crate::config::metadata::{ConfigCategory, ConfigImpact};
use crate::config::Result;
use crate::errors::ConfigurationError;
use crate::field_metadata;
use crate::helius::sender::{
    SenderRegion, DEFAULT_TIP_LAMPORTS, MIN_SWQOS_TIP_LAMPORTS, MIN_TIP_LAMPORTS,
};

config_struct! {
    pub struct HeliusConfig {
        /// Master switch. Off, the stack never opens a socket and never spends
        /// a credit.
        #[metadata(field_metadata! { impact: ConfigImpact::High, category: ConfigCategory::CopyTrading, })]
        enabled: bool = false,

        /// The Helius API key. Hidden: it is a credential, not a setting.
        #[metadata(field_metadata! { impact: ConfigImpact::High, category: ConfigCategory::Api, hidden: true, })]
        api_key: String = String::new(),

        /// The Helius WebSocket endpoint. `beta` carries preconfirmation.
        #[metadata(field_metadata! { impact: ConfigImpact::Low, category: ConfigCategory::Endpoints, })]
        ws_endpoint: String = "wss://beta.helius-rpc.com".to_owned(),

        /// The LaserStream WebSocket endpoint. `mainnet` is the documented
        /// home of `transactionSubscribe`; beta accepts it too.
        #[metadata(field_metadata! { impact: ConfigImpact::Low, category: ConfigCategory::Endpoints, })]
        laserstream_ws_endpoint: String = "wss://mainnet.helius-rpc.com".to_owned(),

        /// Extra wallets the streams also subscribe to. The targets of the copy
        /// tasks that are active in the dashboard are always watched, so this
        /// list only adds wallets; a swap is copied for a wallet only while one
        /// of its copy tasks is active. Helius matches the wallets as
        /// `signerInclude` for preconfirmations and `accountInclude` for the
        /// preprocessed and LaserStream streams.
        #[metadata(field_metadata! { impact: ConfigImpact::High, category: ConfigCategory::CopyTrading, })]
        watched_wallets: Vec<String> = Vec::new(),

        /// Open the preconfirmation stream.
        #[metadata(field_metadata! { impact: ConfigImpact::High, category: ConfigCategory::DataSources, })]
        preconf_enabled: bool = true,

        /// Accept BAM preconfirmations as copy signals. Off, only Helius leader
        /// preconfirmations and the later streams can trigger a copy.
        #[metadata(field_metadata! { impact: ConfigImpact::High, category: ConfigCategory::DataSources, })]
        include_bam: bool = true,

        /// Open the preprocessed-bank stream (the first fallback).
        #[metadata(field_metadata! { impact: ConfigImpact::Medium, category: ConfigCategory::DataSources, })]
        preprocessed_enabled: bool = true,

        /// Open the LaserStream reconciliation stream (the last fallback).
        #[metadata(field_metadata! { impact: ConfigImpact::Medium, category: ConfigCategory::DataSources, })]
        laserstream_enabled: bool = true,

        /// Bounded queue between the receive loops and the copy worker. A full
        /// queue drops frames instead of stalling the socket: Helius disconnects
        /// a client that lets more than 4000 frames back up.
        #[metadata(field_metadata! { min: 256, max: 65536, step: 256, impact: ConfigImpact::Medium, category: ConfigCategory::Performance, })]
        signal_queue_capacity: usize = 4096,

        /// How long a signature stays remembered across the three streams.
        #[metadata(field_metadata! { min: 30, max: 600, step: 30, impact: ConfigImpact::Medium, category: ConfigCategory::Performance, })]
        dedupe_ttl_secs: u64 = 120,

        /// How many signatures the dedupe table may hold.
        #[metadata(field_metadata! { min: 1024, max: 262144, step: 1024, impact: ConfigImpact::Low, category: ConfigCategory::Performance, })]
        dedupe_capacity: usize = 8192,

        /// Keepalive ping interval. Helius drops a socket silent for ten
        /// minutes, so this stays far below that.
        #[metadata(field_metadata! { min: 10, max: 120, step: 5, impact: ConfigImpact::Low, category: ConfigCategory::Connection, })]
        keepalive_ping_secs: u64 = 30,

        /// The Sender region to submit through.
        #[metadata(field_metadata! { impact: ConfigImpact::High, category: ConfigCategory::Endpoints, })]
        sender_region: String = "fra".to_owned(),

        /// Ask Sender for MEV protection.
        #[metadata(field_metadata! { impact: ConfigImpact::Medium, category: ConfigCategory::Safety, })]
        sender_mev_protect: bool = false,

        /// Submit through the staked-only route. Lowers the tip floor to 0.000005
        /// SOL, at the cost of the dual route.
        #[metadata(field_metadata! { impact: ConfigImpact::Medium, category: ConfigCategory::Routing, })]
        sender_swqos_only: bool = false,

        /// The tip paid to Sender, in lamports. Must clear the route's minimum.
        #[metadata(field_metadata! { min: 5000, max: 10000000, step: 1000, impact: ConfigImpact::High, category: ConfigCategory::Fees, })]
        sender_tip_lamports: u64 = DEFAULT_TIP_LAMPORTS,

        /// The compute-unit limit every copy transaction requests.
        #[metadata(field_metadata! { min: 60000, max: 1400000, step: 1000, impact: ConfigImpact::High, category: ConfigCategory::Fees, })]
        sender_compute_unit_limit: u32 = 200_000,

        /// The compute-unit price, in micro-lamports. The total priority fee is
        /// `limit * price / 1_000_000` lamports and must clear the floor.
        #[metadata(field_metadata! { min: 1000, max: 1000000, step: 1000, impact: ConfigImpact::High, category: ConfigCategory::Fees, })]
        sender_compute_unit_price: u64 = 50_000,

        /// How long to wait before re-sending a transaction Sender has not
        /// accepted.
        #[metadata(field_metadata! { min: 200, max: 5000, step: 50, impact: ConfigImpact::Medium, category: ConfigCategory::Retries, })]
        sender_rebroadcast_ms: u64 = 400,

        /// How many submissions one transaction gets.
        #[metadata(field_metadata! { min: 1, max: 5, step: 1, impact: ConfigImpact::Medium, category: ConfigCategory::Retries, })]
        sender_max_attempts: u8 = 2,

        /// How often the Sender connection is warmed with `GET /ping`.
        #[metadata(field_metadata! { min: 1000, max: 30000, step: 500, impact: ConfigImpact::Low, category: ConfigCategory::ConnectionPooling, })]
        sender_warm_interval_ms: u64 = 3000,

        /// How often the recent blockhash is refreshed. A blockhash stays valid
        /// for 60-90 s, so a poll every few seconds is enough: a 500 ms poll
        /// would spend more than half the Developer plan's monthly credits.
        #[metadata(field_metadata! { min: 1000, max: 20000, step: 500, impact: ConfigImpact::High, category: ConfigCategory::Cache, })]
        blockhash_poll_ms: u64 = 5000,

        /// How often the priority-fee estimate is refreshed. The estimate moves
        /// with congestion, not with every slot, so seconds are enough.
        #[metadata(field_metadata! { min: 1000, max: 60000, step: 500, impact: ConfigImpact::Medium, category: ConfigCategory::Cache, })]
        priority_fee_poll_ms: u64 = 10000,

        /// The `getPriorityFeeEstimate` level: `Min`, `Low`, `Medium`, `High`,
        /// `VeryHigh` or `UnsafeMax`.
        #[metadata(field_metadata! { impact: ConfigImpact::Medium, category: ConfigCategory::Fees, })]
        priority_fee_level: String = "High".to_owned(),

        /// The maximum slot lag a copy may have before the kill switch refuses
        /// it.
        #[metadata(field_metadata! { min: 0, max: 16, step: 1, impact: ConfigImpact::High, category: ConfigCategory::Safety, })]
        max_slot_lag: u64 = 2,

        /// The maximum build time a copy may take before the kill switch refuses
        /// it.
        #[metadata(field_metadata! { min: 50, max: 5000, step: 10, impact: ConfigImpact::High, category: ConfigCategory::Safety, })]
        max_processing_ms: u64 = 250,

        /// The most a copy-buy may pay over the target's own fill price, in
        /// percent. The target is already out of the pool when the copy
        /// arrives; a fill far above its price is a loss before the position is
        /// even open. A copy that would enter higher is skipped and its claim
        /// completed, so the wallet watcher does not execute it either. While
        /// the guard is on, a signal that does not carry both sides of the
        /// target's buy is skipped as well: the premium cannot be measured, so
        /// nothing would bound what the copy pays. A negative value turns the
        /// guard off.
        #[metadata(field_metadata! { min: 0.0, max: 100.0, step: 0.5, impact: ConfigImpact::High, category: ConfigCategory::Safety, })]
        max_entry_premium_pct: f64 = 15.0,

        /// Receive the slot lifecycle events (`bank_created`, `bank_frozen`).
        /// They cost no credits and feed the live slot clock, which the kill
        /// switch, the rebroadcast timing and the latency telemetry read. Sent
        /// only when `helius` is in the stream's `includeSource`.
        #[metadata(field_metadata! { impact: ConfigImpact::Low, category: ConfigCategory::DataSources, })]
        include_slot_status: bool = true,

        /// Exit a copied position when the target transaction itself fails,
        /// instead of holding a position the target never opened.
        #[metadata(field_metadata! { impact: ConfigImpact::High, category: ConfigCategory::Exit, })]
        auto_exit_on_target_fail: bool = true,

        /// Turn off screener discovery and pool polling while copying. Saves
        /// credits, at the cost of the exploratory views. Pools of held
        /// positions keep being priced.
        #[metadata(field_metadata! { impact: ConfigImpact::Medium, category: ConfigCategory::Discovery, })]
        pure_copy_mode: bool = false,

        /// When no native venue builder fits the target's swap (a CPI route,
        /// an aggregator, an unknown program), route the copy through the
        /// configured swap routers (Jupiter, Raptor) and submit it through
        /// Sender all the same. Off, such swaps are skipped.
        #[metadata(field_metadata! { impact: ConfigImpact::High, category: ConfigCategory::Routing, })]
        allow_router_fallback: bool = true,

        /// Log a periodic credit-usage estimate for the Helius streams.
        #[metadata(field_metadata! { impact: ConfigImpact::Low, category: ConfigCategory::Monitoring, })]
        credit_usage_logging: bool = true,
    }
}

impl HeliusConfig {
    /// The lowest tip the selected route accepts.
    pub fn minimum_tip_lamports(&self) -> u64 {
        if self.sender_swqos_only {
            MIN_SWQOS_TIP_LAMPORTS
        } else {
            MIN_TIP_LAMPORTS
        }
    }

    /// The total priority fee the configured limit and price produce.
    pub fn priority_fee_lamports(&self) -> u64 {
        u64::from(self.sender_compute_unit_limit)
            .saturating_mul(self.sender_compute_unit_price)
            .div_ceil(1_000_000)
    }

    /// The configured Sender region, defaulting to Frankfurt.
    pub fn sender_region(&self) -> SenderRegion {
        SenderRegion::from_id(&self.sender_region).unwrap_or_default()
    }

    /// Whether the copy fast path has everything it needs to start.
    ///
    /// The wallets come from the active copy tasks, so only the key matters
    /// here. An enabled section without a key is valid: the bot boots and the
    /// dashboard can be used to enter the key.
    pub fn is_runnable(&self) -> bool {
        self.enabled && !self.api_key.trim().is_empty()
    }

    /// Whether the copy fast path should stay the only credit consumer: no
    /// screener discovery and no pool polling for tokens that are not held.
    pub fn pure_copy_mode(&self) -> bool {
        self.enabled && self.pure_copy_mode
    }

    pub fn validate(&self) -> Result<()> {
        if self.enabled {
            for wallet in &self.watched_wallets {
                if wallet.trim().len() < 32 {
                    return Err(ConfigurationError::Generic {
                        message: format!("`{wallet}` does not look like a Solana address"),
                    }
                    .into());
                }
            }
        }

        if !self.preconf_enabled && !self.preprocessed_enabled && !self.laserstream_enabled {
            return Err(ConfigurationError::Generic {
                message: "At least one Helius stream must stay enabled".to_owned(),
            }
            .into());
        }

        if SenderRegion::from_id(&self.sender_region).is_none() {
            let known = SenderRegion::ALL
                .iter()
                .map(|region| region.id())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(ConfigurationError::Generic {
                message: format!(
                    "Unknown Sender region `{}`; expected one of {known}",
                    self.sender_region
                ),
            }
            .into());
        }

        let minimum_tip = self.minimum_tip_lamports();
        if self.sender_tip_lamports < minimum_tip {
            return Err(ConfigurationError::Generic {
                message: format!(
                    "Sender tip must be at least {minimum_tip} lamports for this route"
                ),
            }
            .into());
        }

        if !(60_000..=1_400_000).contains(&self.sender_compute_unit_limit) {
            return Err(ConfigurationError::Generic {
                message: "Compute-unit limit must be between 60000 and 1400000".to_owned(),
            }
            .into());
        }

        if self.priority_fee_lamports() < crate::helius::sender::MIN_PRIORITY_FEE_LAMPORTS {
            return Err(ConfigurationError::Generic {
                message: format!(
                    "Priority fee must be at least {} lamports; raise the compute-unit price",
                    crate::helius::sender::MIN_PRIORITY_FEE_LAMPORTS
                ),
            }
            .into());
        }

        if !(1..=5).contains(&self.sender_max_attempts) {
            return Err(ConfigurationError::Generic {
                message: "Sender attempts must be between 1 and 5".to_owned(),
            }
            .into());
        }

        if !(256..=65_536).contains(&self.signal_queue_capacity) {
            return Err(ConfigurationError::Generic {
                message: "The signal queue must hold between 256 and 65536 frames".to_owned(),
            }
            .into());
        }

        if !(30..=600).contains(&self.dedupe_ttl_secs) {
            return Err(ConfigurationError::Generic {
                message: "The signature TTL must be between 30 and 600 seconds".to_owned(),
            }
            .into());
        }

        if !(1024..=262_144).contains(&self.dedupe_capacity) {
            return Err(ConfigurationError::Generic {
                message: "The signature table must hold between 1024 and 262144 entries".to_owned(),
            }
            .into());
        }

        if !(10..=120).contains(&self.keepalive_ping_secs) {
            return Err(ConfigurationError::Generic {
                message: "The keepalive interval must be between 10 and 120 seconds".to_owned(),
            }
            .into());
        }

        if !(200..=5_000).contains(&self.sender_rebroadcast_ms) {
            return Err(ConfigurationError::Generic {
                message: "The rebroadcast interval must be between 200 and 5000 ms".to_owned(),
            }
            .into());
        }

        if !(1_000..=20_000).contains(&self.blockhash_poll_ms) {
            return Err(ConfigurationError::Generic {
                message: "The blockhash poll must run every 1000 to 20000 ms".to_owned(),
            }
            .into());
        }

        if !(1_000..=60_000).contains(&self.priority_fee_poll_ms) {
            return Err(ConfigurationError::Generic {
                message: "The priority-fee poll must run every 1000 to 60000 ms".to_owned(),
            }
            .into());
        }

        if self.max_processing_ms < 50 {
            return Err(ConfigurationError::Generic {
                message: "The processing-time limit must be at least 50 ms".to_owned(),
            }
            .into());
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{HeliusConfig, MIN_TIP_LAMPORTS};
    use crate::helius::sender::DEFAULT_TIP_LAMPORTS;

    fn configured() -> HeliusConfig {
        HeliusConfig {
            enabled: true,
            api_key: "key".to_owned(),
            watched_wallets: vec!["9WzDXwBbmkg8ZTbNMqUxvQRAyrZzDsGYdLVL9zYtAWWM".to_owned()],
            ..HeliusConfig::default()
        }
    }

    #[test]
    fn the_defaults_are_inert_and_valid() {
        let config = HeliusConfig::default();
        assert!(!config.enabled);
        assert!(!config.is_runnable());
        assert!(config.validate().is_ok());
    }

    #[test]
    fn an_enabled_stack_needs_a_key_to_run_but_never_blocks_the_rest() {
        let mut config = configured();
        assert!(config.validate().is_ok());
        assert!(config.is_runnable());

        // No key yet: the section is saved and the bot boots, so the key can be
        // entered in the dashboard; the stack simply does not start.
        config.api_key.clear();
        assert!(config.validate().is_ok());
        assert!(!config.is_runnable());

        // The wallets come from the copy tasks, so the list may be empty.
        let mut config = configured();
        config.watched_wallets.clear();
        assert!(config.validate().is_ok());
        assert!(config.is_runnable());
    }

    #[test]
    fn a_malformed_wallet_is_still_refused() {
        let mut config = configured();
        config.watched_wallets.push("not-an-address".to_owned());
        assert!(config.validate().is_err());
    }

    #[test]
    fn the_default_tip_is_three_milli_sol_and_stays_adjustable() {
        let config = HeliusConfig::default();
        assert_eq!(config.sender_tip_lamports, DEFAULT_TIP_LAMPORTS);
        assert_eq!(config.sender_tip_lamports, 3_000_000);

        let mut config = configured();
        config.sender_tip_lamports = MIN_TIP_LAMPORTS;
        assert_eq!(config.sender_tip_lamports, 1_000_000);
        assert!(config.validate().is_ok());
    }

    /// The example a user copies into `config.toml` names the same tip as the
    /// code default, and parses as the section it claims to be.
    #[test]
    fn the_shipped_example_names_the_default_tip() {
        let example = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/config.helius.example.toml"
        ));
        let table: toml::Table = toml::from_str(example).expect("the example parses");
        let section = table
            .get("helius")
            .and_then(toml::Value::as_table)
            .expect("the example is a [helius] section");
        assert_eq!(
            section
                .get("sender_tip_lamports")
                .and_then(toml::Value::as_integer),
            Some(3_000_000)
        );
        let config: HeliusConfig = section
            .clone()
            .try_into()
            .expect("the example fits the schema");
        assert_eq!(config.sender_tip_lamports, DEFAULT_TIP_LAMPORTS);
        assert_eq!(config.sender_tip_lamports, 3_000_000);
    }

    #[test]
    fn the_router_fallback_and_the_slot_lifecycle_events_are_on_by_default() {
        let config = HeliusConfig::default();
        assert!(config.allow_router_fallback);
        assert!(config.include_slot_status);
        assert!(!config.pure_copy_mode);
    }

    #[test]
    fn an_unknown_region_is_refused_and_frankfurt_is_the_default() {
        let mut config = configured();
        config.sender_region = "ber".to_owned();
        assert!(config.validate().is_err());

        config.sender_region = "FRA".to_owned();
        assert!(config.validate().is_ok());
        assert_eq!(config.sender_region().id(), "fra");
    }

    #[test]
    fn the_tip_must_clear_the_route_minimum() {
        let mut config = configured();
        config.sender_tip_lamports = 999_999;
        assert!(config.validate().is_err());

        config.sender_swqos_only = true;
        config.sender_tip_lamports = 5_000;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn the_default_priority_fee_clears_the_floor() {
        let config = configured();
        assert!(config.priority_fee_lamports() >= 5_000);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn disabling_every_stream_is_refused() {
        let mut config = configured();
        config.preconf_enabled = false;
        config.preprocessed_enabled = false;
        config.laserstream_enabled = false;
        assert!(config.validate().is_err());
    }

    #[test]
    fn out_of_range_queues_and_intervals_are_refused() {
        let mut config = configured();
        config.signal_queue_capacity = 16;
        assert!(config.validate().is_err());

        let mut config = configured();
        config.keepalive_ping_secs = 3;
        assert!(config.validate().is_err());

        let mut config = configured();
        config.dedupe_ttl_secs = 5;
        assert!(config.validate().is_err());
    }
}
