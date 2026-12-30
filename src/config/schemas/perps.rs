// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Perps copy module: the switch, the network, the account and the limits that hold
//! for every task.

use crate::config::metadata::{ConfigCategory, ConfigImpact};
use crate::config::Result;
use crate::errors::ConfigurationError;
use crate::field_metadata;

config_struct! {
    pub struct PerpsConfig {
        /// Master switch. Off, the perps copy service never starts: no socket,
        /// no request, no order.
        #[metadata(field_metadata! { impact: ConfigImpact::High, category: ConfigCategory::CopyTrading, restart_required: true, })]
        enabled: bool = false,

        /// The Hyperliquid network the account lives on: `mainnet` or
        /// `testnet`. Paper tasks need neither.
        #[metadata(field_metadata! { impact: ConfigImpact::High, category: ConfigCategory::CopyTrading, restart_required: true, })]
        network: String = "mainnet".to_owned(),

        /// The account whose positions are traded: the 0x address of the
        /// Hyperliquid account behind the pump.fun perps account. Hidden: the
        /// settings catalog does not serve it, the perps page shows it masked.
        #[metadata(field_metadata! { impact: ConfigImpact::High, category: ConfigCategory::Api, hidden: true, })]
        account_address: String = String::new(),

        /// The sub-account (vault) to trade on, when the USDC sits there
        /// instead of on the main account. Empty means the main account.
        #[metadata(field_metadata! { impact: ConfigImpact::High, category: ConfigCategory::Api, hidden: true, })]
        vault_address: String = String::new(),

        /// The highest leverage any task may use. A task copies the leverage
        /// of its source, capped by this value and by the market's own limit.
        #[metadata(field_metadata! { min: 1, max: 20, step: 1, impact: ConfigImpact::High, category: ConfigCategory::Safety, restart_required: true, })]
        max_leverage: u32 = 20,

        /// The margin all open perps positions may use together, in USDC.
        #[metadata(field_metadata! { min: 10.0, max: 100000.0, step: 10.0, impact: ConfigImpact::High, category: ConfigCategory::Safety, restart_required: true, })]
        total_margin_usdc: f64 = 300.0,

        /// The oldest an opening signal may be when it is traded, in
        /// milliseconds. Closes are never bound by it.
        #[metadata(field_metadata! { min: 500, max: 10000, step: 100, impact: ConfigImpact::Medium, category: ConfigCategory::Performance, restart_required: true, })]
        max_signal_age_ms: i64 = 2_000,
    }
}

/// An address the exchange accepts: `0x` followed by exactly 40 hex digits,
/// in either case. An empty field means "not set".
fn is_address(value: &str) -> bool {
    let value = value.trim();
    let Some(digits) = value.strip_prefix("0x").or_else(|| value.strip_prefix("0X")) else {
        return value.is_empty();
    };
    digits.len() == 40 && digits.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl PerpsConfig {
    pub fn validate(&self) -> Result<()> {
        let network = self.network.trim().to_ascii_lowercase();
        if network != "mainnet" && network != "testnet" {
            return Err(ConfigurationError::Generic {
                message: format!(
                    "Unknown perps network `{}`; expected mainnet or testnet",
                    self.network
                ),
            }
            .into());
        }

        if !(1..=20).contains(&self.max_leverage) {
            return Err(ConfigurationError::Generic {
                message: "The perps leverage must be between 1 and 20".to_owned(),
            }
            .into());
        }

        if !self.total_margin_usdc.is_finite() || self.total_margin_usdc < 10.0 {
            return Err(ConfigurationError::Generic {
                message: "The perps total margin must be at least 10 USDC".to_owned(),
            }
            .into());
        }

        if !(500..=10_000).contains(&self.max_signal_age_ms) {
            return Err(ConfigurationError::Generic {
                message: "The perps signal age must be between 500 and 10000 ms".to_owned(),
            }
            .into());
        }

        for (name, value) in [
            ("account", &self.account_address),
            ("vault", &self.vault_address),
        ] {
            if !is_address(value) {
                return Err(ConfigurationError::Generic {
                    message: format!(
                        "The perps {name} address must be empty or 0x followed by 40 hex digits"
                    ),
                }
                .into());
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDRESS: &str = "0x1234567890abcdef1234567890abcdef12345678";

    fn config() -> PerpsConfig {
        PerpsConfig::default()
    }

    #[test]
    fn the_defaults_are_inert_and_valid() {
        let config = config();
        assert!(!config.enabled);
        assert_eq!(config.network, "mainnet");
        assert_eq!(config.account_address, "");
        assert_eq!(config.vault_address, "");
        assert_eq!(config.max_leverage, 20);
        assert_eq!(config.total_margin_usdc, 300.0);
        assert_eq!(config.max_signal_age_ms, 2_000);
        config.validate().expect("the defaults are valid");
    }

    #[test]
    fn only_the_two_known_networks_are_accepted() {
        for network in ["mainnet", "testnet", " Testnet "] {
            let mut config = config();
            config.network = network.to_string();
            assert!(config.validate().is_ok(), "{network} is accepted");
        }

        let mut config = config();
        config.network = "devnet".to_string();
        assert!(config.validate().is_err());
    }

    #[test]
    fn the_leverage_stays_between_one_and_twenty() {
        for leverage in [0, 21, 100] {
            let mut config = config();
            config.max_leverage = leverage;
            assert!(config.validate().is_err(), "{leverage}x is refused");
        }

        for leverage in [1, 10, 20] {
            let mut config = config();
            config.max_leverage = leverage;
            assert!(config.validate().is_ok(), "{leverage}x is accepted");
        }
    }

    #[test]
    fn the_total_margin_is_a_finite_amount_of_at_least_ten_usdc() {
        for total in [0.0, 9.99, -5.0, f64::NAN, f64::INFINITY] {
            let mut config = config();
            config.total_margin_usdc = total;
            assert!(config.validate().is_err(), "{total} is refused");
        }

        for total in [10.0, 300.0] {
            let mut config = config();
            config.total_margin_usdc = total;
            assert!(config.validate().is_ok(), "{total} is accepted");
        }
    }

    #[test]
    fn a_signal_is_not_older_than_ten_seconds_or_younger_than_half_a_second() {
        for age in [-1, 0, 499, 10_001] {
            let mut config = config();
            config.max_signal_age_ms = age;
            assert!(config.validate().is_err(), "{age} ms is refused");
        }

        for age in [500, 2_000, 10_000] {
            let mut config = config();
            config.max_signal_age_ms = age;
            assert!(config.validate().is_ok(), "{age} ms is accepted");
        }
    }

    #[test]
    fn an_address_is_either_empty_or_complete() {
        for value in ["", ADDRESS, &ADDRESS.to_uppercase()] {
            let mut config = config();
            config.account_address = value.to_string();
            config.vault_address = value.to_string();
            assert!(config.validate().is_ok(), "{value} is accepted");
        }

        for value in [
            "0x123",
            &ADDRESS[2..],
            &format!("0x{}", "z".repeat(40)),
            &format!("{ADDRESS}00"),
        ] {
            let mut config = config();
            config.account_address = value.to_string();
            assert!(config.validate().is_err(), "{value} is refused");

            let mut config = PerpsConfig::default();
            config.vault_address = value.to_string();
            assert!(config.validate().is_err(), "{value} is refused");
        }
    }

    #[test]
    fn the_addresses_stay_out_of_the_settings_catalog() {
        let metadata = PerpsConfig::field_metadata();
        for name in ["account_address", "vault_address"] {
            assert_eq!(
                metadata.get(name).and_then(|field| field.hidden),
                Some(true),
                "{name} is hidden"
            );
        }
        for name in [
            "enabled",
            "network",
            "max_leverage",
            "total_margin_usdc",
            "max_signal_age_ms",
        ] {
            assert_eq!(
                metadata.get(name).and_then(|field| field.hidden),
                None,
                "{name} is shown"
            );
        }
    }
}
