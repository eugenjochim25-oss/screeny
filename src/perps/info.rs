// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! What the exchange's info endpoint answers, and the questions that produce it.

use std::collections::HashMap;

use super::api::HyperliquidApi;
use super::error::ApiError;
use super::types::SourceFill;
use super::{now_ms, redact};

/// One perpetual market.
#[derive(Debug, Clone, PartialEq)]
pub struct MarketInfo {
    pub coin: String,
    /// The asset index the exchange addresses this market with.
    pub asset: u32,
    pub sz_decimals: u8,
    pub max_leverage: u32,
}

/// One position of an account, as the exchange reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct ExchangePosition {
    pub coin: String,
    /// The signed size: positive is long, negative is short, zero is closed.
    pub szi: f64,
    pub entry_px: f64,
    /// `true` for cross margin, `false` for isolated.
    pub cross: bool,
    pub leverage: u32,
    pub liquidation_px: Option<f64>,
    pub margin_used: f64,
    pub position_value: f64,
    pub unrealized_pnl: f64,
}

/// The state of one account at one moment.
#[derive(Debug, Clone, PartialEq)]
pub struct AccountState {
    pub positions: Vec<ExchangePosition>,
    pub account_value: f64,
    pub total_margin_used: f64,
    pub withdrawable: f64,
    /// When this state was fetched, in milliseconds since the epoch.
    pub fetched_at_ms: i64,
    /// `true` when the spot balance is what backs the positions, as in a unified
    /// account: the perps margin summary of such an account says nothing about it.
    pub spot_collateral: bool,
}

impl AccountState {
    /// The position in `coin`, if the account has an entry for it.
    pub fn position(&self, coin: &str) -> Option<&ExchangePosition> {
        self.positions.iter().find(|position| position.coin == coin)
    }

    /// The same account with `spot_usdc` as its collateral, the way a unified account
    /// is: the balance backs the positions, and what they tie up is the margin of the
    /// isolated positions plus the initial margin of the cross positions, which the
    /// exchange reports no margin for.
    pub fn with_spot_collateral(self, spot_usdc: f64) -> AccountState {
        let tied_up: f64 = self
            .positions
            .iter()
            .map(|position| {
                if position.cross {
                    position.position_value / f64::from(position.leverage.max(1))
                } else {
                    position.margin_used
                }
            })
            .sum();
        AccountState {
            account_value: spot_usdc,
            total_margin_used: tied_up,
            withdrawable: (spot_usdc - tied_up).max(0.0),
            spot_collateral: true,
            ..self
        }
    }
}

/// A number the exchange sends either as a JSON number or as a string.
fn number(value: &serde_json::Value) -> Option<f64> {
    match value {
        serde_json::Value::Number(number) => number.as_f64(),
        serde_json::Value::String(text) => text.parse::<f64>().ok(),
        _ => None,
    }
}

/// The number at `path`, which must be there.
fn required_number(value: &serde_json::Value, path: &str) -> Result<f64, String> {
    value
        .pointer(path)
        .and_then(number)
        .ok_or_else(|| format!("`{path}` is missing or not a number"))
}

/// The number at `path`, or zero when it is absent.
fn optional_number(value: &serde_json::Value, path: &str) -> f64 {
    value.pointer(path).and_then(number).unwrap_or(0.0)
}

/// The text at `path`, which must be there.
fn required_text(value: &serde_json::Value, path: &str) -> Result<String, String> {
    value
        .pointer(path)
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("`{path}` is missing or not a text"))
}

/// Read the market list. The index of a coin in the answer is its asset index.
pub fn parse_meta(value: &serde_json::Value) -> Result<Vec<MarketInfo>, String> {
    let universe = value
        .get("universe")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "the market list has no `universe`".to_string())?;
    universe
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            Ok(MarketInfo {
                coin: required_text(entry, "/name")?,
                asset: index as u32,
                sz_decimals: json_number(entry, "/szDecimals")? as u8,
                max_leverage: json_number(entry, "/maxLeverage")? as u32,
            })
        })
        .collect()
}

/// A number the market list sends as a JSON number; a string is not accepted here.
fn json_number(value: &serde_json::Value, path: &str) -> Result<f64, String> {
    value
        .pointer(path)
        .and_then(serde_json::Value::as_f64)
        .ok_or_else(|| format!("`{path}` is missing or not a number"))
}

/// Read the state of an account that was fetched at `now_ms`.
///
/// A position the exchange does not report a liquidation price for gets `None`; the
/// price is shown but never used for a decision.
pub fn parse_clearinghouse(value: &serde_json::Value, now_ms: i64) -> Result<AccountState, String> {
    let entries = value
        .get("assetPositions")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "the account state has no `assetPositions`".to_string())?;
    let mut positions = Vec::with_capacity(entries.len());
    for entry in entries {
        let position = entry
            .get("position")
            .ok_or_else(|| "an asset position has no `position`".to_string())?;
        let cross = match position.pointer("/leverage/type").and_then(serde_json::Value::as_str) {
            Some("cross") => true,
            Some("isolated") => false,
            _ => {
                return Err(
                    "`/leverage/type` is missing or neither `cross` nor `isolated`".to_string(),
                )
            }
        };
        positions.push(ExchangePosition {
            coin: required_text(position, "/coin")?,
            szi: required_number(position, "/szi")?,
            entry_px: optional_number(position, "/entryPx"),
            cross,
            leverage: required_number(position, "/leverage/value")? as u32,
            liquidation_px: position.pointer("/liquidationPx").and_then(number),
            margin_used: optional_number(position, "/marginUsed"),
            position_value: optional_number(position, "/positionValue"),
            unrealized_pnl: optional_number(position, "/unrealizedPnl"),
        });
    }
    Ok(AccountState {
        positions,
        account_value: required_number(value, "/marginSummary/accountValue")?,
        total_margin_used: required_number(value, "/marginSummary/totalMarginUsed")?,
        withdrawable: required_number(value, "/withdrawable")?,
        fetched_at_ms: now_ms,
        spot_collateral: false,
    })
}

/// The USDC of a spot state: what backs every position of a unified account. Without
/// USDC the account has nothing that backs a position.
pub fn parse_spot_usdc(value: &serde_json::Value) -> Result<f64, String> {
    let balances = value
        .get("balances")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "the spot state has no `balances`".to_string())?;
    let mut usdc = 0.0;
    for balance in balances {
        if required_text(balance, "/coin")? == "USDC" {
            usdc = required_number(balance, "/total")?;
        }
    }
    Ok(usdc)
}

/// Whether an account mode makes the spot balance the collateral of the perps
/// positions. The exchange names `unifiedAccount` and `portfolioMargin`; in both the
/// perps margin summary says nothing about the account. Any other answer, or none at
/// all, is read as a perps balance of its own.
pub fn is_backed_by_spot(mode: &serde_json::Value) -> bool {
    matches!(mode.as_str(), Some("unifiedAccount" | "portfolioMargin"))
}

/// Read the mid prices. Spot prices (prefixed with `@`) and HIP-3 prices (containing
/// `:`) are left out: they are not perpetual markets of the main list.
pub fn parse_mids(value: &serde_json::Value) -> Result<HashMap<String, f64>, String> {
    let prices = value
        .as_object()
        .ok_or_else(|| "the prices are not an object".to_string())?;
    let mut mids = HashMap::with_capacity(prices.len());
    for (coin, price) in prices {
        if coin.starts_with('@') || coin.contains(':') {
            continue;
        }
        let price =
            number(price).ok_or_else(|| format!("the price of `{coin}` is not a number"))?;
        if price > 0.0 {
            mids.insert(coin.clone(), price);
        }
    }
    Ok(mids)
}

/// The market list.
pub async fn meta(api: &HyperliquidApi) -> Result<Vec<MarketInfo>, ApiError> {
    let answer = api
        .info(serde_json::json!({"type": "meta", "dex": ""}))
        .await?;
    parse_meta(&answer).map_err(|message| ApiError::Body(redact(&message)))
}

/// The state of `user`'s account.
pub async fn clearinghouse_state(
    api: &HyperliquidApi,
    user: &str,
) -> Result<AccountState, ApiError> {
    let answer = api
        .info(serde_json::json!({"type": "clearinghouseState", "user": user, "dex": ""}))
        .await?;
    parse_clearinghouse(&answer, now_ms()).map_err(|message| ApiError::Body(redact(&message)))
}

/// The state of the account the module trades on: its positions, and the balance that
/// backs them.
///
/// The mode of the account decides where the balance stands. In a unified account and
/// under portfolio margin it is the spot balance, and a spot state that cannot be read
/// is an error: the account is not known then. A mode that cannot be read leaves the
/// perps state.
pub async fn own_account(api: &HyperliquidApi, user: &str) -> Result<AccountState, ApiError> {
    let (mode, perps) = tokio::join!(
        api.info(serde_json::json!({"type": "userAbstraction", "user": user})),
        clearinghouse_state(api, user),
    );
    let perps = perps?;
    if !mode.as_ref().is_ok_and(is_backed_by_spot) {
        return Ok(perps);
    }
    let answer = api
        .info(serde_json::json!({"type": "spotClearinghouseState", "user": user}))
        .await?;
    let spot_usdc = parse_spot_usdc(&answer).map_err(|message| ApiError::Body(redact(&message)))?;
    Ok(perps.with_spot_collateral(spot_usdc))
}

/// The addresses of `user`'s sub-accounts, lower-cased.
pub async fn sub_accounts(api: &HyperliquidApi, user: &str) -> Result<Vec<String>, ApiError> {
    let answer = api
        .info(serde_json::json!({"type": "subAccounts", "user": user}))
        .await?;
    if answer.is_null() {
        return Ok(Vec::new());
    }
    let entries = answer
        .as_array()
        .ok_or_else(|| ApiError::Body("the sub-account list is not an array".to_string()))?;
    entries
        .iter()
        .map(|entry| {
            entry
                .get("subAccountUser")
                .and_then(serde_json::Value::as_str)
                .map(|address| address.to_ascii_lowercase())
                .ok_or_else(|| ApiError::Body("a sub-account has no address".to_string()))
        })
        .collect()
}

/// The mid prices of all perpetual markets.
pub async fn all_mids(api: &HyperliquidApi) -> Result<HashMap<String, f64>, ApiError> {
    let answer = api
        .info(serde_json::json!({"type": "allMids", "dex": ""}))
        .await?;
    parse_mids(&answer).map_err(|message| ApiError::Body(redact(&message)))
}

/// The fills of `user` since `start_ms`.
pub async fn user_fills_by_time(
    api: &HyperliquidApi,
    user: &str,
    start_ms: i64,
) -> Result<Vec<SourceFill>, ApiError> {
    let answer = api
        .info(serde_json::json!({
            "type": "userFillsByTime",
            "user": user,
            "startTime": start_ms,
            "endTime": now_ms(),
            "aggregateByTime": false,
        }))
        .await?;
    let entries = answer
        .as_array()
        .ok_or_else(|| ApiError::Body("the fill list is not an array".to_string()))?;
    entries
        .iter()
        .map(|entry| {
            SourceFill::from_exchange_json(user, entry)
                .map_err(|message| ApiError::Body(redact(&message)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::perps::api::Network;
    use crate::perps::test_server::{client, request_body, serve, serve_routed};
    use crate::perps::types::OrderSide;

    const META: &str = include_str!("../../tests/fixtures/perps/meta.json");
    const CLEARINGHOUSE: &str = include_str!("../../tests/fixtures/perps/clearinghouse.json");
    const SPOT: &str = include_str!("../../tests/fixtures/perps/spot_clearinghouse.json");
    const MIDS: &str = include_str!("../../tests/fixtures/perps/mids.json");
    const FILLS: &str = include_str!("../../tests/fixtures/perps/fills.json");
    const USER: &str = "0x1111111111111111111111111111111111111111";

    fn api_for(url: &str) -> HyperliquidApi {
        HyperliquidApi::with_client(
            Network::Mainnet,
            &format!("{url}/info"),
            &format!("{url}/exchange"),
            client(),
        )
    }

    /// The bodies of the requests the server received, ordered by their type.
    async fn asked(
        requests: tokio::sync::oneshot::Receiver<Vec<String>>,
    ) -> Vec<serde_json::Value> {
        let requests = tokio::time::timeout(std::time::Duration::from_secs(5), requests)
            .await
            .expect("the server answered every request in time")
            .expect("the server ran to its end");
        let mut bodies: Vec<serde_json::Value> =
            requests.iter().map(|request| request_body(request)).collect();
        bodies.sort_by_key(|body| body["type"].as_str().unwrap_or_default().to_string());
        bodies
    }

    #[test]
    fn the_market_list_keeps_the_index_of_every_coin() {
        let markets =
            parse_meta(&serde_json::from_str(META).unwrap()).expect("the recorded meta parses");
        assert_eq!(markets.len(), 6);
        let btc = &markets[0];
        assert_eq!(
            (btc.coin.as_str(), btc.asset, btc.sz_decimals, btc.max_leverage),
            ("BTC", 0, 5, 40)
        );
        let eth = &markets[1];
        assert_eq!(
            (eth.coin.as_str(), eth.asset, eth.sz_decimals, eth.max_leverage),
            ("ETH", 1, 4, 25)
        );
        let sol = &markets[5];
        assert_eq!(
            (sol.coin.as_str(), sol.asset, sol.sz_decimals, sol.max_leverage),
            ("SOL", 5, 2, 20)
        );
    }

    #[test]
    fn a_market_list_without_a_universe_or_with_an_incomplete_coin_is_refused() {
        assert!(parse_meta(&serde_json::json!({})).is_err());
        assert!(parse_meta(&serde_json::json!({"universe": "BTC"})).is_err());
        assert!(parse_meta(&serde_json::json!({"universe": [{"name": "BTC", "szDecimals": 5}]}))
            .is_err());
        assert!(parse_meta(
            &serde_json::json!({"universe": [{"name": "BTC", "szDecimals": 5, "maxLeverage": "40"}]})
        )
        .is_err());
    }

    #[test]
    fn an_account_state_reads_its_positions_and_its_margin() {
        let state = parse_clearinghouse(
            &serde_json::from_str(CLEARINGHOUSE).unwrap(),
            1_700_000_000_000,
        )
        .expect("the account state parses");
        assert_eq!(state.fetched_at_ms, 1_700_000_000_000);
        assert_eq!(state.account_value, 5000.0);
        assert_eq!(state.total_margin_used, 3070.0);
        assert_eq!(state.withdrawable, 1930.0);
        assert_eq!(state.positions.len(), 3);

        let btc = state.position("BTC").expect("BTC position");
        assert_eq!(btc.szi, -0.5);
        assert_eq!(btc.entry_px, 47000.0);
        assert!(!btc.cross);
        assert_eq!(btc.leverage, 10);
        assert_eq!(btc.liquidation_px, None);
        assert_eq!(btc.margin_used, 2350.0);
        assert_eq!(btc.position_value, 23500.0);
        assert_eq!(btc.unrealized_pnl, -28.95);

        let eth = state.position("ETH").expect("ETH position");
        assert_eq!(eth.szi, 10.0);
        assert!(eth.cross);
        assert_eq!(eth.leverage, 20);
        assert_eq!(eth.liquidation_px, Some(1200.5));

        // A closed position stays in the list: it still carries the account's
        // leverage setting for the coin.
        let sol = state.position("SOL").expect("SOL entry");
        assert_eq!(sol.szi, 0.0);
        assert_eq!(sol.leverage, 5);

        assert!(state.position("DOGE").is_none());
    }

    #[test]
    fn an_account_state_without_positions_or_with_a_broken_position_is_refused() {
        assert!(parse_clearinghouse(&serde_json::json!({}), 0).is_err());

        let mut value: serde_json::Value = serde_json::from_str(CLEARINGHOUSE).unwrap();
        value["assetPositions"][0]["position"]["szi"] = serde_json::json!("many");
        assert!(parse_clearinghouse(&value, 0).is_err());

        let mut value: serde_json::Value = serde_json::from_str(CLEARINGHOUSE).unwrap();
        value["assetPositions"][0]["position"]["leverage"]["type"] = serde_json::json!("portfolio");
        assert!(parse_clearinghouse(&value, 0).is_err());

        let mut value: serde_json::Value = serde_json::from_str(CLEARINGHOUSE).unwrap();
        value["marginSummary"]["accountValue"] = serde_json::json!(null);
        assert!(parse_clearinghouse(&value, 0).is_err());
    }

    #[test]
    fn the_spot_balance_is_the_usdc_of_the_spot_state() {
        let usdc = parse_spot_usdc(&serde_json::from_str(SPOT).unwrap())
            .expect("the recorded spot state parses");
        assert_eq!(usdc, 4_000.0);

        // Without USDC the account has nothing that backs a position.
        assert_eq!(
            parse_spot_usdc(&serde_json::json!({"balances": []})).unwrap(),
            0.0
        );
        assert_eq!(
            parse_spot_usdc(
                &serde_json::json!({"balances": [{"coin": "HYPE", "token": 150, "total": "1.5"}]})
            )
            .unwrap(),
            0.0
        );

        assert!(parse_spot_usdc(&serde_json::json!({})).is_err());
        assert!(parse_spot_usdc(&serde_json::json!({"balances": {}})).is_err());
        assert!(parse_spot_usdc(&serde_json::json!({"balances": [{"total": "1.0"}]})).is_err());
        assert!(
            parse_spot_usdc(&serde_json::json!({"balances": [{"coin": "USDC", "total": "many"}]}))
                .is_err()
        );
    }

    #[test]
    fn only_a_unified_account_and_a_portfolio_margin_are_backed_by_the_spot_balance() {
        assert!(is_backed_by_spot(&serde_json::json!("unifiedAccount")));
        assert!(is_backed_by_spot(&serde_json::json!("portfolioMargin")));
        for mode in ["disabled", "default", "dexAbstraction", "standard", ""] {
            assert!(!is_backed_by_spot(&serde_json::json!(mode)), "{mode}");
        }
        assert!(!is_backed_by_spot(&serde_json::json!(null)));
        assert!(!is_backed_by_spot(&serde_json::json!(1)));
        assert!(!is_backed_by_spot(&serde_json::json!({})));
    }

    #[test]
    fn a_unified_account_is_backed_by_its_spot_balance() {
        let state = parse_clearinghouse(
            &serde_json::from_str(CLEARINGHOUSE).unwrap(),
            1_700_000_000_000,
        )
        .expect("the account state parses");
        assert!(!state.spot_collateral);

        let unified = state.clone().with_spot_collateral(4_000.0);
        assert!(unified.spot_collateral);
        assert_eq!(unified.fetched_at_ms, 1_700_000_000_000);
        assert_eq!(unified.positions, state.positions);
        assert_eq!(unified.account_value, 4_000.0);
        // The margin of the positions: 2350 isolated and 14400 / 20 cross.
        assert_eq!(unified.total_margin_used, 3_070.0);
        assert_eq!(unified.withdrawable, 930.0);

        // The free margin never goes below zero.
        assert_eq!(state.with_spot_collateral(1_000.0).withdrawable, 0.0);
    }

    #[test]
    fn the_margin_of_a_unified_account_is_what_its_positions_tie_up() {
        let position = |cross: bool, margin_used: &str| {
            serde_json::json!({
                "assetPositions": [{"position": {
                    "coin": "BTC",
                    "szi": "0.5",
                    "leverage": {"type": if cross { "cross" } else { "isolated" }, "value": 10},
                    "positionValue": "23500.0",
                    "marginUsed": margin_used,
                }}],
                "marginSummary": {"accountValue": "0.0", "totalMarginUsed": "0.0"},
                "withdrawable": "0.0",
            })
        };

        // The exchange reports no margin for a cross position: it is the initial
        // margin of its leverage.
        let cross = parse_clearinghouse(&position(true, "0.0"), 0)
            .unwrap()
            .with_spot_collateral(4_000.0);
        assert_eq!(cross.total_margin_used, 2_350.0);
        assert_eq!(cross.withdrawable, 1_650.0);

        // An isolated position ties up what the exchange reports, margin added by
        // hand included.
        let isolated = parse_clearinghouse(&position(false, "3000.0"), 0)
            .unwrap()
            .with_spot_collateral(4_000.0);
        assert_eq!(isolated.total_margin_used, 3_000.0);
        assert_eq!(isolated.withdrawable, 1_000.0);
    }

    #[tokio::test]
    async fn the_own_account_of_a_standard_mode_is_the_perps_state() {
        let (url, requests) = serve_routed(vec![
            ("userAbstraction", "200 OK", r#""default""#),
            ("clearinghouseState", "200 OK", CLEARINGHOUSE),
        ])
        .await;

        let state = own_account(&api_for(&url), USER).await.unwrap();

        assert!(!state.spot_collateral);
        assert_eq!(state.account_value, 5_000.0);
        assert_eq!(state.withdrawable, 1_930.0);
        assert_eq!(state.position("BTC").unwrap().szi, -0.5);
        assert_eq!(
            asked(requests).await,
            vec![
                serde_json::json!({"type": "clearinghouseState", "user": USER, "dex": ""}),
                serde_json::json!({"type": "userAbstraction", "user": USER}),
            ]
        );
    }

    #[tokio::test]
    async fn the_own_account_of_a_unified_mode_is_backed_by_the_spot_balance() {
        let (url, requests) = serve_routed(vec![
            ("userAbstraction", "200 OK", r#""unifiedAccount""#),
            ("clearinghouseState", "200 OK", CLEARINGHOUSE),
            ("spotClearinghouseState", "200 OK", SPOT),
        ])
        .await;

        let state = own_account(&api_for(&url), USER).await.unwrap();

        assert!(state.spot_collateral);
        assert_eq!(state.account_value, 4_000.0);
        assert_eq!(state.total_margin_used, 3_070.0);
        assert_eq!(state.withdrawable, 930.0);
        assert_eq!(state.position("BTC").unwrap().szi, -0.5);
        assert_eq!(
            asked(requests).await,
            vec![
                serde_json::json!({"type": "clearinghouseState", "user": USER, "dex": ""}),
                serde_json::json!({"type": "spotClearinghouseState", "user": USER}),
                serde_json::json!({"type": "userAbstraction", "user": USER}),
            ]
        );
    }

    #[tokio::test]
    async fn an_account_mode_that_cannot_be_read_leaves_the_perps_state() {
        // An endpoint that does not know the question.
        let (url, _requests) = serve_routed(vec![
            (
                "userAbstraction",
                "422 Unprocessable Entity",
                r#"{"error":"unknown type"}"#,
            ),
            ("clearinghouseState", "200 OK", CLEARINGHOUSE),
        ])
        .await;
        let state = own_account(&api_for(&url), USER).await.unwrap();
        assert!(!state.spot_collateral);
        assert_eq!(state.withdrawable, 1_930.0);

        // An answer that is not a mode.
        let (url, _requests) = serve_routed(vec![
            ("userAbstraction", "200 OK", "null"),
            ("clearinghouseState", "200 OK", CLEARINGHOUSE),
        ])
        .await;
        let state = own_account(&api_for(&url), USER).await.unwrap();
        assert!(!state.spot_collateral);
        assert_eq!(state.withdrawable, 1_930.0);
    }

    #[tokio::test]
    async fn a_unified_account_whose_spot_balance_cannot_be_read_is_an_error() {
        let (url, _requests) = serve_routed(vec![
            ("userAbstraction", "200 OK", r#""unifiedAccount""#),
            ("clearinghouseState", "200 OK", CLEARINGHOUSE),
            ("spotClearinghouseState", "200 OK", r#"{"balances": "none"}"#),
        ])
        .await;

        assert!(own_account(&api_for(&url), USER).await.is_err());
    }

    #[test]
    fn only_perpetual_prices_are_kept() {
        let mids = parse_mids(&serde_json::from_str(MIDS).unwrap()).expect("the prices parse");
        assert_eq!(mids.len(), 3);
        assert_eq!(mids.get("BTC"), Some(&47057.5));
        assert_eq!(mids.get("ETH"), Some(&1449.85));
        assert_eq!(mids.get("SOL"), Some(&57.992));
        assert!(mids
            .keys()
            .all(|coin| !coin.starts_with('@') && !coin.contains(':')));
    }

    #[test]
    fn a_price_that_is_not_a_number_is_refused_and_a_price_of_zero_is_left_out() {
        let value = serde_json::json!({"BTC": "47057.5", "ETH": "n/a"});
        assert!(parse_mids(&value).is_err());
        assert!(parse_mids(&serde_json::json!([1, 2])).is_err());

        let value = serde_json::json!({"BTC": "47057.5", "OLD": "0"});
        let mids = parse_mids(&value).expect("prices parse");
        assert_eq!(mids.len(), 1);
        assert_eq!(mids.get("BTC"), Some(&47057.5));
    }

    #[tokio::test]
    async fn the_market_list_is_asked_for_by_type() {
        let (url, request) = serve("200 OK", META).await;
        let markets = meta(&api_for(&url)).await.unwrap();
        assert_eq!(markets[0].coin, "BTC");
        assert_eq!(
            request_body(&request.await.unwrap()),
            serde_json::json!({"type": "meta", "dex": ""})
        );
    }

    #[tokio::test]
    async fn the_account_state_is_asked_for_by_address() {
        let (url, request) = serve("200 OK", CLEARINGHOUSE).await;
        let state = clearinghouse_state(&api_for(&url), USER).await.unwrap();
        assert_eq!(state.position("BTC").unwrap().szi, -0.5);
        assert_eq!(
            request_body(&request.await.unwrap()),
            serde_json::json!({"type": "clearinghouseState", "user": USER, "dex": ""})
        );
    }

    #[tokio::test]
    async fn sub_accounts_are_returned_lower_cased_and_none_is_an_empty_list() {
        let (url, request) = serve(
            "200 OK",
            r#"[{"name":"x","subAccountUser":"0xAbCdEf0000000000000000000000000000000001","master":"0x1"}]"#,
        )
        .await;
        let subs = sub_accounts(&api_for(&url), USER).await.unwrap();
        assert_eq!(subs, vec!["0xabcdef0000000000000000000000000000000001"]);
        assert_eq!(
            request_body(&request.await.unwrap()),
            serde_json::json!({"type": "subAccounts", "user": USER})
        );

        let (url, _request) = serve("200 OK", "null").await;
        assert!(sub_accounts(&api_for(&url), USER).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_prices_are_asked_for_by_type() {
        let (url, request) = serve("200 OK", MIDS).await;
        let mids = all_mids(&api_for(&url)).await.unwrap();
        assert_eq!(mids.get("SOL"), Some(&57.992));
        assert_eq!(
            request_body(&request.await.unwrap()),
            serde_json::json!({"type": "allMids", "dex": ""})
        );
    }

    #[tokio::test]
    async fn the_fills_since_a_time_are_read_with_their_numbers() {
        let (url, request) = serve("200 OK", FILLS).await;
        let fills = user_fills_by_time(&api_for(&url), USER, 1_700_000_000_000)
            .await
            .unwrap();
        assert_eq!(fills.len(), 2);
        assert_eq!(fills[0].coin, "BTC");
        assert_eq!(fills[0].side, OrderSide::Sell);
        assert_eq!(fills[0].start_position, 0.0);
        assert_eq!(fills[0].address, USER);
        assert_eq!(fills[1].start_position, -0.5);

        let body = request_body(&request.await.unwrap());
        assert_eq!(body["type"], "userFillsByTime");
        assert_eq!(body["user"], USER);
        assert_eq!(body["startTime"], serde_json::json!(1_700_000_000_000i64));
        assert_eq!(body["aggregateByTime"], false);
        assert!(body["endTime"].as_i64().unwrap() >= 1_700_000_000_000);
    }
}
