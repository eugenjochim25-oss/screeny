// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Shared types of the perps copy module.

use serde::{Deserialize, Serialize};

use crate::trader::paper::TradingMode;

/// The side of an order on the exchange.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OrderSide {
    Buy,
    Sell,
}

impl OrderSide {
    /// Parse the exchange's one-letter code (`B` buys, `A` sells).
    pub fn from_exchange(value: &str) -> Option<Self> {
        match value {
            "B" => Some(OrderSide::Buy),
            "A" => Some(OrderSide::Sell),
            _ => None,
        }
    }

    /// The exchange's one-letter code.
    pub fn as_exchange(self) -> &'static str {
        match self {
            OrderSide::Buy => "B",
            OrderSide::Sell => "A",
        }
    }

    /// The persisted and serialized id.
    pub fn as_str(self) -> &'static str {
        match self {
            OrderSide::Buy => "buy",
            OrderSide::Sell => "sell",
        }
    }

    /// Parse a persisted id; `None` for anything else.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "buy" => Some(OrderSide::Buy),
            "sell" => Some(OrderSide::Sell),
            _ => None,
        }
    }

    /// `+1.0` for a buy and `-1.0` for a sell: the direction a fill moves a signed
    /// position.
    pub fn sign(self) -> f64 {
        match self {
            OrderSide::Buy => 1.0,
            OrderSide::Sell => -1.0,
        }
    }
}

/// The direction of a position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PositionSide {
    Long,
    Short,
}

impl PositionSide {
    /// The direction of a signed position size; `None` for flat.
    pub fn from_signed(size: f64) -> Option<Self> {
        if size > 0.0 {
            Some(PositionSide::Long)
        } else if size < 0.0 {
            Some(PositionSide::Short)
        } else {
            None
        }
    }

    /// The persisted and serialized id.
    pub fn as_str(self) -> &'static str {
        match self {
            PositionSide::Long => "long",
            PositionSide::Short => "short",
        }
    }

    /// Parse a persisted id; `None` for anything else.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "long" => Some(PositionSide::Long),
            "short" => Some(PositionSide::Short),
            _ => None,
        }
    }

    /// The order side that opens a position of this direction.
    pub fn opening_order_side(self) -> OrderSide {
        match self {
            PositionSide::Long => OrderSide::Buy,
            PositionSide::Short => OrderSide::Sell,
        }
    }

    /// The order side that reduces a position of this direction.
    pub fn closing_order_side(self) -> OrderSide {
        match self {
            PositionSide::Long => OrderSide::Sell,
            PositionSide::Short => OrderSide::Buy,
        }
    }

    /// `+1.0` for a long and `-1.0` for a short.
    pub fn sign(self) -> f64 {
        match self {
            PositionSide::Long => 1.0,
            PositionSide::Short => -1.0,
        }
    }
}

/// One fill of a watched wallet, as the exchange reports it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceFill {
    /// The wallet that traded, lower-cased.
    pub address: String,
    /// The exchange's trade id; unique per wallet and used to recognise a fill again.
    pub tid: u64,
    /// The exchange's order id.
    pub oid: u64,
    pub coin: String,
    pub side: OrderSide,
    pub px: f64,
    pub sz: f64,
    /// The signed position size before this fill.
    pub start_position: f64,
    /// The exchange's fill time in milliseconds.
    pub time_ms: i64,
    /// The exchange's own description, for example `Open Long`.
    pub dir: String,
    pub hash: String,
    /// Set when the fill came from a liquidation.
    pub liquidation: bool,
}

impl SourceFill {
    /// Read one fill of `user` from the exchange's JSON. Numbers arrive as strings or
    /// as JSON numbers; either is accepted.
    pub fn from_exchange_json(user: &str, value: &serde_json::Value) -> Result<Self, String> {
        let field = |name: &str| {
            value
                .get(name)
                .ok_or_else(|| format!("fill without `{name}`"))
        };
        let number = |name: &str| -> Result<f64, String> {
            let parsed = match field(name)? {
                serde_json::Value::String(text) => text.parse::<f64>().ok(),
                serde_json::Value::Number(raw) => raw.as_f64(),
                _ => None,
            };
            parsed
                .filter(|number| number.is_finite())
                .ok_or_else(|| format!("fill with a bad `{name}`"))
        };
        let integer = |name: &str| -> Result<u64, String> {
            field(name)?
                .as_u64()
                .ok_or_else(|| format!("fill with a bad `{name}`"))
        };
        let text = |name: &str| -> Result<String, String> {
            field(name)?
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("fill with a bad `{name}`"))
        };

        let side = OrderSide::from_exchange(&text("side")?)
            .ok_or_else(|| "fill with an unknown side".to_string())?;
        let time_ms = field("time")?
            .as_i64()
            .ok_or_else(|| "fill with a bad `time`".to_string())?;

        Ok(SourceFill {
            address: user.to_lowercase(),
            tid: integer("tid")?,
            oid: integer("oid")?,
            coin: text("coin")?,
            side,
            px: number("px")?,
            sz: number("sz")?,
            start_position: number("startPosition")?,
            time_ms,
            dir: value
                .get("dir")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string(),
            hash: value
                .get("hash")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string(),
            liquidation: value
                .get("liquidation")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
        })
    }
}

/// What a fill does to the position of the wallet that traded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SignalKind {
    /// The wallet had no position and now has one.
    Open,
    /// The wallet made an existing position larger.
    Increase,
    /// The wallet made an existing position smaller.
    Decrease,
    /// The wallet closed its position.
    Close,
    /// The wallet changed the direction of its position in one fill.
    Flip,
}

impl SignalKind {
    /// The persisted and serialized id.
    pub fn as_str(self) -> &'static str {
        match self {
            SignalKind::Open => "open",
            SignalKind::Increase => "increase",
            SignalKind::Decrease => "decrease",
            SignalKind::Close => "close",
            SignalKind::Flip => "flip",
        }
    }

    /// Parse a persisted id; `None` for anything else.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "open" => Some(SignalKind::Open),
            "increase" => Some(SignalKind::Increase),
            "decrease" => Some(SignalKind::Decrease),
            "close" => Some(SignalKind::Close),
            "flip" => Some(SignalKind::Flip),
            _ => None,
        }
    }
}

/// A fill of a watched wallet together with what it means for the wallet's position.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceSignal {
    pub address: String,
    pub fill: SourceFill,
    pub kind: SignalKind,
    /// The signed position size before the fill.
    pub before: f64,
    /// The signed position size after the fill.
    pub after: f64,
}

/// Where a position of the user's own account stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PositionStatus {
    /// Open on the exchange.
    Open,
    /// A close was sent but did not fill completely; the reconciler keeps trying.
    Closing,
    /// Closed on the exchange.
    Closed,
}

impl PositionStatus {
    /// The persisted and serialized id.
    pub fn as_str(self) -> &'static str {
        match self {
            PositionStatus::Open => "open",
            PositionStatus::Closing => "closing",
            PositionStatus::Closed => "closed",
        }
    }

    /// Parse a persisted id; `None` for anything else.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "open" => Some(PositionStatus::Open),
            "closing" => Some(PositionStatus::Closing),
            "closed" => Some(PositionStatus::Closed),
            _ => None,
        }
    }
}

/// One watched wallet with the settings it is copied with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PerpsTask {
    pub id: i64,
    pub name: String,
    /// The watched wallet, lower-cased.
    pub address: String,
    /// The markets that are copied, in the exchange's spelling.
    pub coins: Vec<String>,
    pub enabled: bool,
    pub mode: TradingMode,
    /// The margin one position gets, in USDC.
    pub margin_per_trade_usdc: f64,
    /// The highest leverage this task uses, whatever the source uses.
    pub max_leverage: u32,
    /// Source positions below this notional are not copied.
    pub min_source_notional_usdc: f64,
    /// The slippage cap of an opening order, as a fraction of the mid price.
    pub slippage_pct: f64,
    /// The slippage cap of a closing order, as a fraction of the mid price.
    pub close_slippage_pct: f64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

impl PerpsTask {
    /// Whether this task copies `coin`. The spelling of the exchange decides.
    pub fn watches(&self, coin: &str) -> bool {
        self.coins.iter().any(|watched| watched == coin)
    }
}

/// One position of the user's own account that a task opened.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PerpsPosition {
    pub id: i64,
    pub task_id: i64,
    pub coin: String,
    pub side: PositionSide,
    pub size: f64,
    pub entry_px: f64,
    pub leverage: u32,
    pub margin_usdc: f64,
    pub mode: TradingMode,
    pub status: PositionStatus,
    /// Why the position was closed, for example `source` or `external`.
    pub close_reason: Option<String>,
    pub opened_at_ms: i64,
    pub closed_at_ms: Option<i64>,
    /// The fill of the source that opened this position.
    pub source_tid: u64,
}

impl PerpsPosition {
    /// The size with its direction: positive for a long, negative for a short.
    pub fn signed_size(&self) -> f64 {
        self.side.sign() * self.size
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn task() -> PerpsTask {
        PerpsTask {
            id: 1,
            name: "top trader".to_string(),
            address: "0xsource".to_string(),
            coins: vec!["BTC".to_string(), "ETH".to_string(), "SOL".to_string()],
            enabled: true,
            mode: TradingMode::Paper,
            margin_per_trade_usdc: 50.0,
            max_leverage: 20,
            min_source_notional_usdc: 100.0,
            slippage_pct: 0.003,
            close_slippage_pct: 0.01,
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_000_000,
        }
    }

    fn position(side: PositionSide) -> PerpsPosition {
        PerpsPosition {
            id: 7,
            task_id: 1,
            coin: "BTC".to_string(),
            side,
            size: 0.5,
            entry_px: 60000.0,
            leverage: 10,
            margin_usdc: 50.0,
            mode: TradingMode::Paper,
            status: PositionStatus::Open,
            close_reason: None,
            opened_at_ms: 1_700_000_000_000,
            closed_at_ms: None,
            source_tid: 42,
        }
    }

    #[test]
    fn a_position_side_knows_its_sign() {
        assert_eq!(PositionSide::Long.sign(), 1.0);
        assert_eq!(PositionSide::Short.sign(), -1.0);
    }

    #[test]
    fn a_position_status_translates_between_its_id_and_itself() {
        assert_eq!(PositionStatus::Open.as_str(), "open");
        assert_eq!(PositionStatus::Closing.as_str(), "closing");
        assert_eq!(PositionStatus::Closed.as_str(), "closed");
        assert_eq!(PositionStatus::parse("closing"), Some(PositionStatus::Closing));
        assert_eq!(PositionStatus::parse("gone"), None);
    }

    #[test]
    fn a_signal_kind_translates_between_its_id_and_itself() {
        for kind in [
            SignalKind::Open,
            SignalKind::Increase,
            SignalKind::Decrease,
            SignalKind::Close,
            SignalKind::Flip,
        ] {
            assert_eq!(SignalKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(SignalKind::parse("open"), Some(SignalKind::Open));
        assert_eq!(SignalKind::parse("flip"), Some(SignalKind::Flip));
        assert_eq!(SignalKind::parse("liquidated"), None);
        assert_eq!(SignalKind::parse(""), None);
    }

    #[test]
    fn a_task_watches_exactly_its_markets() {
        let task = task();
        assert!(task.watches("BTC"));
        assert!(task.watches("SOL"));
        assert!(!task.watches("DOGE"));
        // The exchange's spelling decides: `kPEPE` and `KPEPE` are different markets.
        assert!(!task.watches("btc"));
    }

    #[test]
    fn a_position_reports_its_size_with_its_direction() {
        assert_eq!(position(PositionSide::Long).signed_size(), 0.5);
        assert_eq!(position(PositionSide::Short).signed_size(), -0.5);
    }

    const FILL: &str = r#"{"cloid":null,"closedPnl":"0.0","coin":"BTC","crossed":true,
        "dir":"Open Long","fee":"1.248","feeToken":"USDC","hash":"0xabc","oid":123,
        "px":"62400.0","side":"B","startPosition":"0.0","sz":"0.4","tid":987,
        "time":1700000000000,"twapId":null}"#;

    #[test]
    fn order_sides_translate_between_the_exchange_code_and_the_stored_id() {
        assert_eq!(OrderSide::from_exchange("B"), Some(OrderSide::Buy));
        assert_eq!(OrderSide::from_exchange("A"), Some(OrderSide::Sell));
        assert_eq!(OrderSide::from_exchange("X"), None);
        assert_eq!(OrderSide::Buy.as_exchange(), "B");
        assert_eq!(OrderSide::Sell.as_exchange(), "A");
        assert_eq!(OrderSide::parse("buy"), Some(OrderSide::Buy));
        assert_eq!(OrderSide::parse("hold"), None);
        assert_eq!(OrderSide::Buy.sign(), 1.0);
        assert_eq!(OrderSide::Sell.sign(), -1.0);
    }

    #[test]
    fn position_sides_know_the_orders_that_open_and_reduce_them() {
        assert_eq!(PositionSide::from_signed(0.5), Some(PositionSide::Long));
        assert_eq!(PositionSide::from_signed(-0.5), Some(PositionSide::Short));
        assert_eq!(PositionSide::from_signed(0.0), None);
        assert_eq!(PositionSide::Long.opening_order_side(), OrderSide::Buy);
        assert_eq!(PositionSide::Long.closing_order_side(), OrderSide::Sell);
        assert_eq!(PositionSide::Short.opening_order_side(), OrderSide::Sell);
        assert_eq!(PositionSide::Short.closing_order_side(), OrderSide::Buy);
        assert_eq!(PositionSide::parse("short"), Some(PositionSide::Short));
        assert_eq!(PositionSide::parse("flat"), None);
    }

    #[test]
    fn a_fill_is_read_with_its_numbers_as_strings() {
        let fill = SourceFill::from_exchange_json("0xAbC", &serde_json::from_str(FILL).unwrap())
            .expect("the recorded fill parses");
        assert_eq!(fill.address, "0xabc");
        assert_eq!(fill.tid, 987);
        assert_eq!(fill.oid, 123);
        assert_eq!(fill.coin, "BTC");
        assert_eq!(fill.side, OrderSide::Buy);
        assert_eq!(fill.px, 62400.0);
        assert_eq!(fill.sz, 0.4);
        assert_eq!(fill.start_position, 0.0);
        assert_eq!(fill.time_ms, 1_700_000_000_000);
        assert_eq!(fill.dir, "Open Long");
        assert_eq!(fill.hash, "0xabc");
        assert!(!fill.liquidation);
    }

    #[test]
    fn a_fill_also_accepts_numbers_and_marks_a_liquidation() {
        let value = json!({"coin":"ETH","side":"A","px":1500.5,"sz":"2","startPosition":"2",
            "tid":1,"oid":2,"time":5,"liquidation":true});
        let fill = SourceFill::from_exchange_json("0x1", &value).expect("fill parses");
        assert_eq!(fill.px, 1500.5);
        assert_eq!(fill.sz, 2.0);
        assert!(fill.liquidation);
    }

    #[test]
    fn a_fill_without_a_required_field_or_with_a_bad_number_is_refused() {
        let mut value: serde_json::Value = serde_json::from_str(FILL).unwrap();
        value.as_object_mut().unwrap().remove("coin");
        assert!(SourceFill::from_exchange_json("0x1", &value).is_err());

        let mut value: serde_json::Value = serde_json::from_str(FILL).unwrap();
        value["px"] = json!("not-a-number");
        assert!(SourceFill::from_exchange_json("0x1", &value).is_err());

        let mut value: serde_json::Value = serde_json::from_str(FILL).unwrap();
        value["side"] = json!("X");
        assert!(SourceFill::from_exchange_json("0x1", &value).is_err());
    }
}
