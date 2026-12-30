// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! What a fill of a watched wallet does to that wallet's position.

use super::types::{SignalKind, SourceFill, SourceSignal};

/// Positions smaller than this are flat: the exchange reports sizes with a fixed
/// number of decimals, so a closed position can leave a residue of this order.
const FLAT_EPSILON: f64 = 1e-9;

/// Read a fill as a signal: the position before and after it, and what it did.
pub fn classify(fill: &SourceFill) -> SourceSignal {
    let before = fill.start_position;
    let after = before + fill.side.sign() * fill.sz;
    let kind = if is_flat(before) {
        SignalKind::Open
    } else if before * after < 0.0 {
        SignalKind::Flip
    } else if is_flat(after) {
        SignalKind::Close
    } else if after.abs() > before.abs() {
        SignalKind::Increase
    } else {
        SignalKind::Decrease
    };
    SourceSignal {
        address: fill.address.clone(),
        fill: fill.clone(),
        kind,
        before,
        after,
    }
}

fn is_flat(size: f64) -> bool {
    size.abs() <= FLAT_EPSILON
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::perps::types::OrderSide;

    fn fill(side: OrderSide, sz: f64, start: f64) -> SourceFill {
        SourceFill {
            address: "0xsource".to_string(),
            tid: 1,
            oid: 2,
            coin: "BTC".to_string(),
            side,
            px: 60000.0,
            sz,
            start_position: start,
            time_ms: 1_700_000_000_000,
            dir: String::new(),
            hash: String::new(),
            liquidation: false,
        }
    }

    #[test]
    fn a_buy_from_flat_opens_a_long() {
        let signal = classify(&fill(OrderSide::Buy, 0.5, 0.0));
        assert_eq!(signal.kind, SignalKind::Open);
        assert_eq!(signal.before, 0.0);
        assert_eq!(signal.after, 0.5);
        assert_eq!(signal.address, "0xsource");
    }

    #[test]
    fn a_sell_from_flat_opens_a_short() {
        let signal = classify(&fill(OrderSide::Sell, 0.5, 0.0));
        assert_eq!(signal.kind, SignalKind::Open);
        assert_eq!(signal.after, -0.5);
    }

    #[test]
    fn a_trade_in_the_direction_of_the_position_increases_it() {
        assert_eq!(classify(&fill(OrderSide::Buy, 0.4, 1.0)).kind, SignalKind::Increase);
        assert_eq!(classify(&fill(OrderSide::Buy, 0.4, 1.0)).after, 1.4);
        assert_eq!(classify(&fill(OrderSide::Sell, 1.0, -1.0)).kind, SignalKind::Increase);
        assert_eq!(classify(&fill(OrderSide::Sell, 1.0, -1.0)).after, -2.0);
    }

    #[test]
    fn a_trade_against_the_position_makes_it_smaller() {
        let signal = classify(&fill(OrderSide::Sell, 0.4, 1.0));
        assert_eq!(signal.kind, SignalKind::Decrease);
        assert_eq!(signal.after, 0.6);
        assert_eq!(classify(&fill(OrderSide::Buy, 0.4, -1.0)).kind, SignalKind::Decrease);
    }

    #[test]
    fn a_trade_against_the_position_that_removes_it_closes_it() {
        let signal = classify(&fill(OrderSide::Sell, 1.0, 1.0));
        assert_eq!(signal.kind, SignalKind::Close);
        assert_eq!(signal.after, 0.0);
        assert_eq!(classify(&fill(OrderSide::Buy, 1.0, -1.0)).kind, SignalKind::Close);
    }

    #[test]
    fn a_trade_against_the_position_that_passes_it_flips_it() {
        let signal = classify(&fill(OrderSide::Sell, 2.0, 1.0));
        assert_eq!(signal.kind, SignalKind::Flip);
        assert_eq!(signal.before, 1.0);
        assert_eq!(signal.after, -1.0);
        assert_eq!(classify(&fill(OrderSide::Buy, 2.0, -1.0)).kind, SignalKind::Flip);
    }

    #[test]
    fn a_residue_of_the_exchange_rounding_counts_as_flat() {
        assert_eq!(classify(&fill(OrderSide::Sell, 0.001, 0.001)).kind, SignalKind::Close);
        assert_eq!(classify(&fill(OrderSide::Buy, 0.001, 0.0)).kind, SignalKind::Open);
    }
}
