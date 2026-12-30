// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Slippage resolution for position operations.
//!
//! Every swap gets its slippage from the config (`trader.slippage.*`). A MANUAL trade
//! may additionally carry a per-trade override, which the user set in the trade
//! dialog to force a fill on an illiquid token. The AUTO-TRADER never sets one — it
//! always passes `None` and stays fully config-driven. Paper fills quote with the same
//! slippage as the live swaps they stand in for.

use crate::config::with_config;

/// Slippage (in percent) for an ENTRY swap (open / DCA).
///
/// `None` → the configured quote default.
pub(crate) fn entry_slippage(override_pct: Option<f64>) -> f64 {
    override_pct.unwrap_or_else(|| with_config(|cfg| cfg.trader.slippage.quote_default_pct))
}

/// Slippage ladder (in percent) for an EXIT swap (close / partial close).
///
/// Exits retry with escalating slippage so a position can always be got out of. An
/// override REPLACES the starting rung but does not disable the escalation: the
/// ladder becomes the override followed by every configured step ABOVE it.
///
/// This matters. Simply substituting the override would let a user who picks 1% get
/// stuck in a position the configured 3/10/25 ladder would have exited; and simply
/// prepending it would leave lower rungs that the user has already rejected. Starting
/// at the user's floor and escalating only upward honours the override AND keeps the
/// safety property that an exit eventually goes through.
pub(crate) fn exit_slippage_ladder(override_pct: Option<f64>) -> Vec<f64> {
    let configured = with_config(|cfg| cfg.trader.slippage.exit_retry_steps_pct.clone());

    let Some(pct) = override_pct else {
        return configured;
    };

    let mut ladder = vec![pct];
    ladder.extend(configured.into_iter().filter(|step| *step > pct));
    ladder
}

/// The highest slippage a mirrored sell's retries escalate to, in percent.
const MIRROR_SELL_SLIPPAGE_CAP_PCT: f64 = 25.0;

/// What each retry of a mirrored sell adds to the slippage, in percent.
const MIRROR_SELL_RETRY_STEP_PCT: f64 = 5.0;

/// Slippage ladder (in percent) for a MIRRORED sell — one that copies a target
/// wallet's own exit.
///
/// A mirrored sell is late by construction: the target has already sold, the pool
/// has moved, and the first send is the one most likely to miss its slippage. It
/// therefore gets its first rung plus exactly two immediate retries, +5 and +10
/// points, and waits only the short mirror pause between them (the caller picks
/// it with [`rung_backoff_for`]). The configured ladder would spend two seconds
/// per rung on a price that is gone by then.
///
/// The retries stop at 25 %: paying more than that to get out costs more than the
/// position is worth, so the remaining exit is left to the next attempt. An
/// override above the cap is the user's floor and is never lowered.
fn mirror_sell_slippage_ladder(override_pct: Option<f64>) -> Vec<f64> {
    let base = entry_slippage(override_pct);
    let cap = base.max(MIRROR_SELL_SLIPPAGE_CAP_PCT);
    vec![
        base,
        (base + MIRROR_SELL_RETRY_STEP_PCT).min(cap),
        (base + 2.0 * MIRROR_SELL_RETRY_STEP_PCT).min(cap),
    ]
}

/// The ladder an exit sells through: the mirror ladder for a mirrored sell, the
/// configured one for every other exit.
pub(crate) fn exit_ladder_for(mirrored: bool, override_pct: Option<f64>) -> Vec<f64> {
    if mirrored {
        mirror_sell_slippage_ladder(override_pct)
    } else {
        exit_slippage_ladder(override_pct)
    }
}

/// The pause between the rungs [`exit_ladder_for`] selected: the short mirror
/// pause for a mirrored sell, the ordinary rung pause for every other exit.
pub(crate) fn rung_backoff_for(mirrored: bool) -> std::time::Duration {
    if mirrored {
        super::MIRROR_RUNG_BACKOFF
    } else {
        super::SLIPPAGE_RUNG_BACKOFF
    }
}

#[cfg(test)]
mod tests {
    //! L0 (pure) unit tests for slippage resolution. Co-located because the functions
    //! are crate-private and unreachable from the `tests/` integration crates. Config
    //! is initialised to defaults in-memory (quote_default_pct = 1.0,
    //! exit_retry_steps_pct = [3, 10, 25]).
    use super::*;
    use crate::config::schemas::Config;
    use crate::config::utils::CONFIG;

    fn init_config() {
        let _ = CONFIG.get_or_init(|| std::sync::RwLock::new(Config::default()));
    }

    #[test]
    fn entry_none_follows_config_default() {
        init_config();
        assert_eq!(entry_slippage(None), 1.0);
    }

    #[test]
    fn entry_override_is_used_verbatim() {
        init_config();
        assert_eq!(entry_slippage(Some(7.5)), 7.5);
    }

    #[test]
    fn exit_none_is_the_configured_ladder() {
        init_config();
        assert_eq!(exit_slippage_ladder(None), vec![3.0, 10.0, 25.0]);
    }

    #[test]
    fn exit_override_below_all_steps_prepends_and_keeps_them() {
        init_config();
        // A 1% floor must not strand the user: the configured escalation still runs above it.
        assert_eq!(exit_slippage_ladder(Some(1.0)), vec![1.0, 3.0, 10.0, 25.0]);
    }

    #[test]
    fn exit_override_between_steps_drops_lower_rungs() {
        init_config();
        // 5% starts the ladder; the already-rejected 3% rung is dropped, higher rungs stay.
        assert_eq!(exit_slippage_ladder(Some(5.0)), vec![5.0, 10.0, 25.0]);
    }

    #[test]
    fn exit_override_is_first_rung_and_ladder_is_ascending() {
        init_config();
        let ladder = exit_slippage_ladder(Some(12.0));
        assert_eq!(
            ladder.first(),
            Some(&12.0),
            "override must be the starting rung"
        );
        assert!(
            ladder.windows(2).all(|w| w[0] < w[1]),
            "ladder must escalate strictly upward: {ladder:?}"
        );
    }

    /// A mirrored sell is already racing the target's exit: two immediate retries at
    /// +5 and +10 points, not the configured slow ladder.
    #[test]
    fn mirror_sell_none_starts_at_the_quote_default_and_escalates_by_five_and_ten() {
        init_config();
        assert_eq!(mirror_sell_slippage_ladder(None), vec![1.0, 6.0, 11.0]);
    }

    #[test]
    fn mirror_sell_override_escalates_by_five_and_ten() {
        init_config();
        assert_eq!(mirror_sell_slippage_ladder(Some(4.0)), vec![4.0, 9.0, 14.0]);
    }

    /// The retries stop at 25%: paying more than that to get out is worse than
    /// holding the remainder for the next attempt.
    #[test]
    fn mirror_sell_retries_stop_at_the_twenty_five_percent_cap() {
        init_config();
        assert_eq!(mirror_sell_slippage_ladder(Some(20.0)), vec![20.0, 25.0, 25.0]);
    }

    /// An override above the cap is the user's floor and is never lowered.
    #[test]
    fn mirror_sell_override_above_the_cap_is_never_lowered() {
        init_config();
        assert_eq!(mirror_sell_slippage_ladder(Some(30.0)), vec![30.0, 30.0, 30.0]);
    }

    /// Only a mirrored sell takes the mirror ladder; every other exit keeps the
    /// configured one.
    #[test]
    fn a_mirrored_exit_uses_the_mirror_ladder_and_every_other_exit_the_configured_one() {
        init_config();
        assert_eq!(exit_ladder_for(true, None), vec![1.0, 6.0, 11.0]);
        assert_eq!(exit_ladder_for(true, Some(4.0)), vec![4.0, 9.0, 14.0]);
        assert_eq!(exit_ladder_for(false, None), vec![3.0, 10.0, 25.0]);
        assert_eq!(exit_ladder_for(false, Some(1.0)), vec![1.0, 3.0, 10.0, 25.0]);
    }

    /// A mirrored sell waits the short mirror pause between its rungs; every other
    /// exit waits the ordinary rung pause.
    #[test]
    fn a_mirrored_sell_waits_the_short_mirror_pause() {
        assert_eq!(
            rung_backoff_for(true),
            std::time::Duration::from_millis(200)
        );
        assert_eq!(rung_backoff_for(false), std::time::Duration::from_secs(2));
    }
}
