// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Number formats the exchange accepts on the wire.
//!
//! Prices carry five significant digits and at most `6 - szDecimals` decimals, sizes
//! are rounded down to `szDecimals`, and every number travels as a plain decimal
//! string with no exponent and no trailing zeros.

use super::types::OrderSide;

/// The wire form of a number: at most eight decimals, no trailing zeros, no exponent.
pub fn float_to_wire(value: f64) -> String {
    let mut text = format!("{value:.8}");
    if text.contains('.') {
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
    }
    if text == "-0" {
        text = "0".to_string();
    }
    text
}

/// Round a price the way the exchange's own client does: five significant digits and
/// at most `6 - szDecimals` decimals.
pub fn round_price(px: f64, sz_decimals: u8) -> f64 {
    if !px.is_finite() || px == 0.0 {
        return px;
    }
    // Four digits after the decimal point of the scientific form are five significant
    // digits; parsing the text back keeps exactly what the exchange's client writes.
    let five: f64 = format!("{px:.4e}").parse().unwrap_or(px);
    let factor = 10f64.powi(6 - i32::from(sz_decimals));
    (five * factor).round() / factor
}

/// Round a size down to `szDecimals` decimals so that a cap is never exceeded.
pub fn round_size_down(sz: f64, sz_decimals: u8) -> f64 {
    if !sz.is_finite() || sz <= 0.0 {
        return 0.0;
    }
    let factor = 10f64.powi(i32::from(sz_decimals));
    // The nudge absorbs the representation error of the multiplication (0.29 * 100 is
    // 28.999999999999996), so a size that sits exactly on a step is not cut below it.
    (sz * factor + 1e-9).floor() / factor
}

/// The limit price of an immediate order: the mid moved against us by `slippage`
/// (a buy pays more, a sell receives less), rounded as the exchange requires.
pub fn marketable_price(mid: f64, side: OrderSide, slippage: f64, sz_decimals: u8) -> f64 {
    let moved = match side {
        OrderSide::Buy => mid * (1.0 + slippage),
        OrderSide::Sell => mid * (1.0 - slippage),
    };
    round_price(moved, sz_decimals)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_numbers_never_carry_trailing_zeros_or_an_exponent() {
        assert_eq!(float_to_wire(47000.0), "47000");
        assert_eq!(float_to_wire(0.001), "0.001");
        assert_eq!(float_to_wire(57.83), "57.83");
        assert_eq!(float_to_wire(1.0 / 3.0), "0.33333333");
        assert_eq!(float_to_wire(-0.0), "0");
        assert_eq!(float_to_wire(123456789.0), "123456789");
    }

    #[test]
    fn wire_numbers_keep_at_most_eight_decimals() {
        assert_eq!(float_to_wire(0.123456789), "0.12345679");
        assert_eq!(float_to_wire(-57.5), "-57.5");
    }

    #[test]
    fn prices_keep_five_significant_digits_within_the_decimals_of_the_market() {
        assert_eq!(round_price(46948.53, 5), 46949.0);
        assert_eq!(round_price(1449.556, 4), 1449.6);
        assert_eq!(round_price(58.16953, 2), 58.17);
    }

    #[test]
    fn sizes_round_down_and_never_below_a_step_boundary() {
        assert_eq!(round_size_down(0.001239, 5), 0.00123);
        assert_eq!(round_size_down(0.29, 2), 0.29);
        assert_eq!(round_size_down(0.8619, 2), 0.86);
        assert_eq!(round_size_down(3.0, 5), 3.0);
    }

    #[test]
    fn a_marketable_price_pays_the_slippage_cap_in_the_direction_of_the_order() {
        assert_eq!(marketable_price(46948.5, OrderSide::Buy, 0.003, 5), 47089.0);
        assert_eq!(marketable_price(58.17, OrderSide::Sell, 0.01, 2), 57.588);
        assert_eq!(marketable_price(100.0, OrderSide::Buy, 0.0, 2), 100.0);
    }
}
