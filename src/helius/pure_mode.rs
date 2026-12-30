// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! What `[helius].pure_copy_mode` switches off, and what it leaves running.
//!
//! Pure copy mode trades only what the copy tasks mirror over the Helius fast
//! path. The screener's own work — discovering tokens, refreshing its filters,
//! polling the reserves of every pool it watches — would keep spending RPC
//! requests and credits on tokens that nothing trades. Each poller asks here on
//! every tick whether it is paused, so the dashboard switch takes effect
//! without a restart.
//!
//! What never pauses is the pricing of pools that quote a token the bot holds:
//! the stop-loss, the trailing stop and the dashboard's P&L depend on it.

use crate::config::HeliusConfig;

/// Whether pure copy mode is on for one `[helius]` section.
///
/// The switch alone is not enough: with Helius disabled nothing is copied over
/// the fast path, and the screener is the only thing that still trades.
pub fn paused(helius: &HeliusConfig) -> bool {
    helius.pure_copy_mode()
}

/// Whether the screener's pollers pause under the configuration in force.
pub fn screener_paused() -> bool {
    crate::config::utils::CONFIG.get().is_some_and(|config| {
        config
            .read()
            .map(|config| paused(&config.helius))
            .unwrap_or(false)
    })
}

/// Which pools a staleness scan may poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolScan {
    /// Every pool that is not blacklisted.
    All,
    /// Only pools that quote a token the bot holds.
    HeldOnly,
}

impl PoolScan {
    /// Whether the reserves of a pool are polled, given that the bot holds
    /// (`held`) or does not hold the token the pool quotes.
    pub fn polls(self, held: bool) -> bool {
        match self {
            Self::All => true,
            Self::HeldOnly => held,
        }
    }
}

/// The scan the configuration in force asks for.
pub fn pool_scan() -> PoolScan {
    if screener_paused() {
        PoolScan::HeldOnly
    } else {
        PoolScan::All
    }
}

/// The mints a pool-discovery tick looks at: the tokens the filter passed,
/// unless the screener is paused.
///
/// The held tokens are added by the caller either way.
pub fn discovery_tail(passed: Vec<String>, screener_paused: bool) -> Vec<String> {
    if screener_paused {
        Vec::new()
    } else {
        passed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::utils::CONFIG;
    use crate::config::Config;

    fn helius(enabled: bool, pure: bool) -> HeliusConfig {
        HeliusConfig {
            enabled,
            pure_copy_mode: pure,
            ..HeliusConfig::default()
        }
    }

    #[test]
    fn pure_copy_mode_needs_an_enabled_helius_section() {
        assert!(paused(&helius(true, true)));
        assert!(
            !paused(&helius(true, false)),
            "ordinary copy trading leaves the screener on"
        );
        assert!(
            !paused(&helius(false, true)),
            "without Helius the screener is the only thing that trades"
        );
    }

    #[test]
    fn the_scan_shrinks_to_held_pools_only_in_pure_mode() {
        assert!(PoolScan::All.polls(false) && PoolScan::All.polls(true));
        assert!(
            !PoolScan::HeldOnly.polls(false),
            "a pool of an unheld token is not polled"
        );
        assert!(
            PoolScan::HeldOnly.polls(true),
            "a held position keeps its price"
        );
    }

    #[test]
    fn a_paused_screener_discovers_no_new_tokens() {
        let passed = vec!["token-a".to_owned(), "token-b".to_owned()];
        assert_eq!(discovery_tail(passed.clone(), false), passed);
        assert!(discovery_tail(passed, true).is_empty());
    }

    /// Each test process starts without a configuration; this one installs a
    /// default and flips the switch the way the dashboard does.
    #[test]
    fn the_pollers_read_the_configuration_in_force() {
        let config = CONFIG.get_or_init(|| std::sync::RwLock::new(Config::default()));
        assert!(
            !screener_paused(),
            "a default configuration runs the screener"
        );
        assert_eq!(pool_scan(), PoolScan::All);

        {
            let mut config = config.write().expect("the configuration lock");
            config.helius.enabled = true;
            config.helius.pure_copy_mode = true;
        }
        assert!(screener_paused());
        assert_eq!(pool_scan(), PoolScan::HeldOnly);

        config
            .write()
            .expect("the configuration lock")
            .helius
            .pure_copy_mode = false;
        assert!(
            !screener_paused(),
            "switching the mode off resumes without a restart"
        );
    }
}
