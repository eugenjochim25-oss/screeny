// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! The typed actions Screeny sends to the exchange and the answers it reads back.
//!
//! Field names and field order are the exchange's wire format: the same bytes are
//! signed (MessagePack) and sent (JSON).

use serde::{Deserialize, Serialize};

use super::signer::Signature;
use crate::chains::evm::primitives::keccak256;

/// How long a limit order stays on the book.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tif {
    /// Immediate or cancel: what is not filled at once is cancelled.
    Ioc,
    /// Add liquidity only.
    Alo,
    /// Good till cancelled.
    Gtc,
}

/// The order type of a limit order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitTif {
    pub tif: Tif,
}

/// The order type of an order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderType {
    pub limit: LimitTif,
}

impl OrderType {
    /// An immediate order: filled at once or cancelled.
    pub fn ioc() -> Self {
        OrderType {
            limit: LimitTif { tif: Tif::Ioc },
        }
    }
}

/// One order on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderWire {
    /// The asset index of the market.
    pub a: u32,
    /// `true` buys, `false` sells.
    pub b: bool,
    /// The limit price.
    pub p: String,
    /// The size in the base asset.
    pub s: String,
    /// `true` when the order may only reduce a position.
    pub r: bool,
    pub t: OrderType,
    /// The client order id: a 128-bit hex string that makes an order idempotent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub c: Option<String>,
}

/// The kind of an action, as the exchange names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionKind {
    #[serde(rename = "order")]
    Order,
    #[serde(rename = "updateLeverage")]
    UpdateLeverage,
}

/// How orders of one action are grouped; the exchange wants `na`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Grouping {
    #[serde(rename = "na")]
    Na,
}

/// The `order` action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderAction {
    #[serde(rename = "type")]
    pub kind: ActionKind,
    pub orders: Vec<OrderWire>,
    pub grouping: Grouping,
}

/// The `updateLeverage` action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateLeverageAction {
    #[serde(rename = "type")]
    pub kind: ActionKind,
    pub asset: u32,
    #[serde(rename = "isCross")]
    pub is_cross: bool,
    pub leverage: u32,
}

/// An action Screeny can sign and send.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Action {
    Order(OrderAction),
    UpdateLeverage(UpdateLeverageAction),
}

impl Action {
    /// The MessagePack bytes of the action. Field names and order are part of the
    /// signature, so the bytes must match the exchange's own client exactly.
    pub fn msgpack(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut serializer = rmp_serde::Serializer::new(&mut bytes).with_struct_map();
        self.serialize(&mut serializer)
            .expect("an action always encodes to MessagePack");
        bytes
    }

    /// The hash the exchange's L1 actions are signed over: Keccak-256 of the action,
    /// the nonce, the vault flag and the expiry.
    pub fn action_hash(
        &self,
        nonce: u64,
        vault: Option<[u8; 20]>,
        expires_after: Option<u64>,
    ) -> [u8; 32] {
        let mut bytes = self.msgpack();
        bytes.extend_from_slice(&nonce.to_be_bytes());
        match vault {
            None => bytes.push(0),
            Some(address) => {
                bytes.push(1);
                bytes.extend_from_slice(&address);
            }
        }
        if let Some(expires) = expires_after {
            bytes.push(0);
            bytes.extend_from_slice(&expires.to_be_bytes());
        }
        keccak256(&bytes)
    }
}

/// A fresh client order id: 128 random bits as a hex string.
pub fn new_cloid() -> String {
    format!("0x{}", uuid::Uuid::new_v4().simple())
}

/// The body of a write request to the exchange.
#[derive(Debug, Serialize)]
pub struct ExchangeRequest<'a> {
    pub action: &'a Action,
    pub nonce: u64,
    pub signature: Signature,
    #[serde(rename = "vaultAddress")]
    pub vault_address: Option<String>,
    #[serde(rename = "expiresAfter")]
    pub expires_after: Option<u64>,
}

/// What the exchange did with one order.
#[derive(Debug, Clone, PartialEq)]
pub enum OrderOutcome {
    /// Filled at once, possibly in part.
    Filled {
        total_sz: f64,
        avg_px: f64,
        oid: u64,
    },
    /// Placed on the book (an immediate order should never come back like this).
    Resting { oid: u64 },
    /// Refused by the exchange, with its reason.
    Rejected(String),
}

/// Check an answer that carries no data (`updateLeverage`).
pub fn parse_ok_response(value: &serde_json::Value) -> Result<(), String> {
    match value.get("status").and_then(serde_json::Value::as_str) {
        Some("ok") => Ok(()),
        Some("err") => Err(exchange_error_text(value)),
        _ => Err("exchange answer without a status".to_string()),
    }
}

/// Read the per-order outcomes of an `order` answer.
pub fn parse_order_response(value: &serde_json::Value) -> Result<Vec<OrderOutcome>, String> {
    match value.get("status").and_then(serde_json::Value::as_str) {
        Some("ok") => {}
        Some("err") => return Err(exchange_error_text(value)),
        _ => return Err("exchange answer without a status".to_string()),
    }
    let statuses = value
        .pointer("/response/data/statuses")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "order answer without statuses".to_string())?;
    statuses.iter().map(parse_order_status).collect()
}

fn exchange_error_text(value: &serde_json::Value) -> String {
    value
        .get("response")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("exchange error without a text")
        .to_string()
}

fn parse_order_status(status: &serde_json::Value) -> Result<OrderOutcome, String> {
    if let Some(filled) = status.get("filled") {
        let total_sz = number_field(filled, "totalSz")?;
        let avg_px = number_field(filled, "avgPx")?;
        let oid = filled
            .get("oid")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| "filled order without an oid".to_string())?;
        return Ok(OrderOutcome::Filled {
            total_sz,
            avg_px,
            oid,
        });
    }
    if let Some(resting) = status.get("resting") {
        let oid = resting
            .get("oid")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| "resting order without an oid".to_string())?;
        return Ok(OrderOutcome::Resting { oid });
    }
    if let Some(error) = status.get("error") {
        let text = error
            .as_str()
            .ok_or_else(|| "order error without a text".to_string())?;
        return Ok(OrderOutcome::Rejected(text.to_string()));
    }
    Err("order status of an unknown kind".to_string())
}

fn number_field(value: &serde_json::Value, name: &str) -> Result<f64, String> {
    let parsed = match value.get(name) {
        Some(serde_json::Value::String(text)) => text.parse::<f64>().ok(),
        Some(serde_json::Value::Number(raw)) => raw.as_f64(),
        _ => None,
    };
    parsed
        .filter(|number| number.is_finite())
        .ok_or_else(|| format!("order status with a bad `{name}`"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn order_action() -> Action {
        Action::Order(OrderAction {
            kind: ActionKind::Order,
            orders: vec![OrderWire {
                a: 0,
                b: true,
                p: "47000".to_string(),
                s: "0.001".to_string(),
                r: false,
                t: OrderType::ioc(),
                c: None,
            }],
            grouping: Grouping::Na,
        })
    }

    #[test]
    fn an_action_serializes_with_the_field_names_and_order_of_the_exchange() {
        let value = serde_json::to_value(order_action()).unwrap();
        assert_eq!(
            value,
            json!({"type":"order","orders":[{"a":0,"b":true,"p":"47000","s":"0.001","r":false,
                "t":{"limit":{"tif":"Ioc"}}}],"grouping":"na"})
        );
        // A `serde_json::Value` sorts its keys, so the order is checked on the action itself.
        let text = serde_json::to_string(&order_action()).unwrap();
        assert_eq!(
            text,
            r#"{"type":"order","orders":[{"a":0,"b":true,"p":"47000","s":"0.001","r":false,"t":{"limit":{"tif":"Ioc"}}}],"grouping":"na"}"#
        );
    }

    #[test]
    fn a_leverage_action_serializes_with_the_field_names_of_the_exchange() {
        let action = Action::UpdateLeverage(UpdateLeverageAction {
            kind: ActionKind::UpdateLeverage,
            asset: 5,
            is_cross: false,
            leverage: 10,
        });
        assert_eq!(
            serde_json::to_string(&action).unwrap(),
            r#"{"type":"updateLeverage","asset":5,"isCross":false,"leverage":10}"#
        );
    }

    #[test]
    fn a_client_order_id_is_128_bits_of_hex() {
        let cloid = new_cloid();
        assert!(cloid.starts_with("0x"));
        assert_eq!(cloid.len(), 34);
        assert!(cloid[2..].bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(cloid, new_cloid());
    }

    #[test]
    fn a_filled_order_reports_its_size_price_and_id() {
        let answer = json!({"status":"ok","response":{"type":"order","data":{"statuses":[
            {"filled":{"totalSz":"0.001","avgPx":"47000.0","oid":123}}]}}});
        assert_eq!(
            parse_order_response(&answer).unwrap(),
            vec![OrderOutcome::Filled {
                total_sz: 0.001,
                avg_px: 47000.0,
                oid: 123
            }]
        );
    }

    #[test]
    fn a_resting_order_and_a_refused_order_are_told_apart() {
        let resting = json!({"status":"ok","response":{"type":"order","data":{"statuses":[
            {"resting":{"oid":124}}]}}});
        assert_eq!(
            parse_order_response(&resting).unwrap(),
            vec![OrderOutcome::Resting { oid: 124 }]
        );

        let refused = json!({"status":"ok","response":{"type":"order","data":{"statuses":[
            {"error":"Order must have minimum value of $10."}]}}});
        assert_eq!(
            parse_order_response(&refused).unwrap(),
            vec![OrderOutcome::Rejected(
                "Order must have minimum value of $10.".to_string()
            )]
        );
    }

    #[test]
    fn an_answer_without_a_status_or_with_an_error_status_is_an_error() {
        assert!(parse_order_response(&json!({"response": "x"})).is_err());
        assert_eq!(
            parse_order_response(&json!({"status":"err","response":"User or API Wallet does not exist."}))
                .unwrap_err(),
            "User or API Wallet does not exist."
        );
        assert!(parse_order_response(&json!({"status":"ok","response":{"type":"order"}})).is_err());
        assert!(parse_order_response(&json!({"status":"ok","response":{"data":{"statuses":[
            {"filled":{"totalSz":"x","avgPx":"1","oid":1}}]}}})).is_err());
    }

    #[test]
    fn an_answer_without_data_is_checked_for_its_status_only() {
        assert!(parse_ok_response(&json!({"status":"ok","response":{"type":"updateLeverage"}})).is_ok());
        assert_eq!(
            parse_ok_response(&json!({"status":"err","response":"Invalid leverage"}))
                .unwrap_err(),
            "Invalid leverage"
        );
        assert!(parse_ok_response(&json!({})).is_err());
    }
}
