// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! The perps module against the exchange's testnet (`https://api.hyperliquid-testnet.xyz`).
//!
//! `#[ignore]` — run on request, never as part of the suite:
//! `cargo nextest run --run-ignored ignored-only -E 'test(perps_testnet)' --success-output immediate`
//!
//! * `the_info_endpoints_answer` only reads.
//! * `a_throwaway_account_is_refused_by_the_exchange` signs with a key nobody knows,
//!   which is its own account and has no funds. It shows how the exchange answers the
//!   module's signed actions; it uses no account of the owner and no money. The
//!   exchange refuses every action of an account without a deposit, so this cannot
//!   show that the signature is accepted — the vectors in `src/perps/signer.rs` and
//!   the funded test below do.
//! * `a_funded_account_opens_and_closes_a_position` trades mock USDC. It needs
//!   `SCREENY_PERPS_TESTNET_ACCOUNT` (the account's 0x address) and
//!   `SCREENY_PERPS_TESTNET_AGENT_KEY` (the key of that account's API wallet) and
//!   skips without them.
//!
//! Every client is built for the testnet and checked for it. Keys and addresses are
//! never printed: the texts of the exchange pass through `redact` first.

use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};

use screenerbot::chains::evm::alloy::primitives::{hex, keccak256};
use screenerbot::perps::actions::{new_cloid, OrderOutcome};
use screenerbot::perps::api::{HyperliquidApi, Network};
use screenerbot::perps::executor::{Exchange, LiveExecutor, OrderRequest};
use screenerbot::perps::info::{self, MarketInfo};
use screenerbot::perps::signer::AgentSigner;
use screenerbot::perps::types::OrderSide;
use screenerbot::perps::wire::{marketable_price, round_size_down};
use screenerbot::perps::{now_ms, redact};

use crate::common;

/// The markets the module copies.
const COINS: [&str; 3] = ["BTC", "ETH", "SOL"];
/// The leverage of the round trip.
const LEVERAGE: u32 = 2;
/// The notional of the round trip's orders in USDC; the exchange's minimum is 10.
const NOTIONAL: f64 = 12.0;
/// The slippage cap of the round trip's orders.
const SLIPPAGE: f64 = 0.01;
/// How often a closing order that did not fill is tried again.
const CLOSE_ATTEMPTS: usize = 3;

/// A client for the testnet. The tests never talk to the mainnet.
fn testnet() -> HyperliquidApi {
    let api = HyperliquidApi::new(Network::Testnet);
    assert_eq!(
        api.network(),
        Network::Testnet,
        "the perps tests run on the testnet only"
    );
    assert!(!api.network().is_mainnet(), "signatures carry the testnet source letter");
    api
}

/// A key nobody knows: derived from the clock, the process and a per-process random
/// value, so that no two runs use the same account. It is never written anywhere.
fn throwaway_key() -> String {
    let mut hasher = RandomState::new().build_hasher();
    hasher.write(b"screeny-perps-testnet");
    let entropy = hasher.finish();
    for attempt in 0..8u32 {
        let seed = format!(
            "screeny-perps-testnet:{}:{}:{entropy}:{attempt}",
            now_ms(),
            std::process::id()
        );
        let key = format!("0x{}", hex::encode(keccak256(seed.as_bytes())));
        if AgentSigner::from_hex(&key).is_ok() {
            return key;
        }
    }
    panic!("no valid throwaway key could be derived");
}

/// The signer of a key nobody knows.
fn throwaway_signer() -> AgentSigner {
    AgentSigner::from_hex(&throwaway_key()).expect("the throwaway key is valid")
}

/// The market of `coin`.
fn market<'a>(markets: &'a [MarketInfo], coin: &str) -> &'a MarketInfo {
    markets
        .iter()
        .find(|market| market.coin == coin)
        .unwrap_or_else(|| panic!("{coin} is listed on the testnet"))
}

/// The price of `coin`.
fn mid(mids: &HashMap<String, f64>, coin: &str) -> f64 {
    let mid = mids
        .get(coin)
        .copied()
        .unwrap_or_else(|| panic!("{coin} has a price on the testnet"));
    assert!(mid.is_finite() && mid > 0.0, "the price of {coin} is positive");
    mid
}

/// The smallest size the market can hold; two sizes that differ by less are the same.
fn step(market: &MarketInfo) -> f64 {
    10f64.powi(-i32::from(market.sz_decimals))
}

/// An immediate order at the mid moved by the slippage cap.
fn order(
    market: &MarketInfo,
    mid: f64,
    side: OrderSide,
    size: f64,
    reduce_only: bool,
) -> OrderRequest {
    OrderRequest {
        asset: market.asset,
        coin: market.coin.clone(),
        side,
        size,
        price: marketable_price(mid, side, SLIPPAGE, market.sz_decimals),
        reduce_only,
        cloid: new_cloid(),
    }
}

/// A size worth about `NOTIONAL` USDC.
fn small_size(market: &MarketInfo, mid: f64) -> f64 {
    let size = round_size_down(NOTIONAL / mid, market.sz_decimals);
    assert!(size > 0.0, "{} can be traded in steps of its size decimals", market.coin);
    size
}

/// An environment variable that is set and not blank.
fn setting(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

#[tokio::test]
#[ignore = "live network: the exchange's testnet, read-only"]
async fn the_info_endpoints_answer() {
    let _guard = common::isolated_env();
    let api = testnet();

    let markets = info::meta(&api).await.expect("the testnet market list");
    for coin in COINS {
        let market = market(&markets, coin);
        assert!(
            market.sz_decimals <= 8 && market.max_leverage >= 1,
            "{coin} has size decimals and a leverage limit"
        );
    }

    let mids = info::all_mids(&api).await.expect("the testnet prices");
    for coin in COINS {
        let price = mid(&mids, coin);
        assert!(price > 0.0, "{coin} has a positive price");
    }

    // An address nobody has used: no positions, no funds, no fills.
    let address = throwaway_signer().address_hex();
    let state = info::clearinghouse_state(&api, &address)
        .await
        .expect("the state of an unused address");
    assert!(
        state.positions.is_empty(),
        "an unused address has no positions"
    );
    assert_eq!(state.account_value, 0.0, "an unused address has no funds");

    let fills = info::user_fills_by_time(&api, &address, 0)
        .await
        .expect("the fills of an unused address");
    assert!(fills.is_empty(), "an unused address has no fills");

    println!(
        "testnet info: {} markets, {} with a price; an unused address is empty",
        markets.len(),
        mids.len()
    );
}

/// How the exchange answered an action of an account without funds.
#[derive(Debug, Clone, PartialEq)]
enum Answer {
    /// The action was carried out.
    Accepted,
    /// The signer was resolved to an account, which lacks margin for the order.
    NoMargin,
    /// The signer is neither an account nor the API wallet of one.
    UnknownAccount,
    /// Anything else, in the exchange's own words.
    Other(String),
}

/// Read the exchange's refusal. The texts are the module's redacted ones.
fn refusal(text: &str) -> Answer {
    let lower = text.to_ascii_lowercase();
    if lower.contains("insufficient margin") {
        Answer::NoMargin
    } else if lower.contains("does not exist") {
        Answer::UnknownAccount
    } else {
        Answer::Other(redact(text))
    }
}

#[tokio::test]
#[ignore = "live network: signs with a throwaway key on the exchange's testnet"]
async fn a_throwaway_account_is_refused_by_the_exchange() {
    let _guard = common::isolated_env();
    let api = testnet();
    let markets = info::meta(&api).await.expect("the testnet market list");
    let mids = info::all_mids(&api).await.expect("the testnet prices");
    let market = market(&markets, "BTC");
    let price = mid(&mids, "BTC");

    let signer = throwaway_signer();
    let state = info::clearinghouse_state(&api, &signer.address_hex())
        .await
        .expect("the state of the throwaway account");
    assert_eq!(state.account_value, 0.0, "the throwaway account has no funds");

    // The throwaway key is the account itself: there is no API wallet to resolve.
    let executor = LiveExecutor::new(api, signer, None);
    let leverage = match executor.set_leverage(market.asset, LEVERAGE).await {
        Ok(()) => Answer::Accepted,
        Err(reason) => refusal(&reason),
    };
    let opening = order(market, price, OrderSide::Buy, small_size(market, price), false);
    let outcome = match executor.place_order(&opening).await {
        Ok(OrderOutcome::Rejected(reason)) => refusal(&reason),
        Ok(OrderOutcome::Filled { .. }) => {
            panic!("an account without funds filled an order")
        }
        Ok(OrderOutcome::Resting { .. }) => {
            panic!("an immediate order of an account without funds rested")
        }
        Err(reason) => refusal(&reason),
    };

    assert!(
        matches!(
            leverage,
            Answer::Accepted | Answer::NoMargin | Answer::UnknownAccount
        ),
        "the exchange did not answer the leverage action as expected: {leverage:?}"
    );
    assert!(
        matches!(outcome, Answer::NoMargin | Answer::UnknownAccount),
        "the exchange did not refuse the order as expected: {outcome:?}"
    );

    match outcome {
        Answer::NoMargin => println!(
            "testnet exchange: the signer was resolved to the throwaway account and the order was refused for lack of margin; the signature is accepted"
        ),
        Answer::UnknownAccount => println!(
            "testnet exchange: the throwaway account is unknown to the exchange; the actions were well formed and reached it, which says nothing about the signature"
        ),
        other => println!("testnet exchange: the order was answered with {other:?}"),
    }
    println!("testnet exchange: leverage action answered with {leverage:?}");
}

#[tokio::test]
#[ignore = "testnet: trades mock USDC of the configured testnet account"]
async fn a_funded_account_opens_and_closes_a_position() {
    let (Some(account), Some(key)) = (
        setting("SCREENY_PERPS_TESTNET_ACCOUNT"),
        setting("SCREENY_PERPS_TESTNET_AGENT_KEY"),
    ) else {
        eprintln!(
            "skipped: SCREENY_PERPS_TESTNET_ACCOUNT and SCREENY_PERPS_TESTNET_AGENT_KEY are not set"
        );
        return;
    };
    let _guard = common::isolated_env();
    let signer = AgentSigner::from_hex(&key)
        .expect("SCREENY_PERPS_TESTNET_AGENT_KEY is 0x followed by 64 hexadecimal digits");

    let api = testnet();
    let markets = info::meta(&api).await.expect("the testnet market list");
    let mids = info::all_mids(&api).await.expect("the testnet prices");
    let before = info::clearinghouse_state(&api, &account)
        .await
        .expect("the state of the testnet account");
    assert!(
        before.account_value > 0.0,
        "the testnet account has no funds; request mock USDC for it first"
    );

    // A market the account is flat in, so that the round trip is the only position touched.
    let market = COINS
        .iter()
        .map(|coin| market(&markets, coin))
        .find(|market| {
            before
                .position(&market.coin)
                .is_none_or(|position| position.szi == 0.0)
        })
        .unwrap_or_else(|| {
            panic!("BTC, ETH and SOL all carry an open position; close one of them first")
        });
    let coin = market.coin.as_str();

    let executor = LiveExecutor::new(testnet(), signer, None);
    executor
        .set_leverage(market.asset, LEVERAGE)
        .await
        .unwrap_or_else(|reason| panic!("the leverage was not set: {}", redact(&reason)));

    let start_ms = now_ms();
    let price = mid(&mids, coin);
    let opening = order(market, price, OrderSide::Buy, small_size(market, price), false);
    let opened = match executor.place_order(&opening).await {
        Ok(OrderOutcome::Filled {
            total_sz,
            avg_px,
            oid,
        }) => (total_sz, avg_px, oid),
        Ok(OrderOutcome::Rejected(reason)) => {
            panic!("the opening order was refused: {}", redact(&reason))
        }
        Ok(OrderOutcome::Resting { .. }) => panic!("the opening order was not filled at once"),
        Err(reason) => panic!("the opening order failed: {}", redact(&reason)),
    };

    let after_open = info::clearinghouse_state(&api, &account)
        .await
        .expect("the state of the testnet account");
    let position = after_open
        .position(coin)
        .unwrap_or_else(|| panic!("the exchange reports the new {coin} position"));
    assert!(
        (position.szi - opened.0).abs() <= step(market),
        "the exchange reports {} {coin} instead of {}",
        position.szi,
        opened.0
    );
    assert_eq!(
        position.leverage, LEVERAGE,
        "the position runs at the leverage that was set"
    );
    assert!(!position.cross, "the position is isolated");

    // Close what was opened, at a fresh price; an order that does not fill is tried again.
    let mut closed = None;
    let mut refusals = Vec::new();
    for _ in 0..CLOSE_ATTEMPTS {
        let mids = info::all_mids(&api).await.expect("the testnet prices");
        let closing = order(market, mid(&mids, coin), OrderSide::Sell, opened.0, true);
        match executor.place_order(&closing).await {
            Ok(OrderOutcome::Filled {
                total_sz,
                avg_px,
                oid,
            }) => {
                closed = Some((total_sz, avg_px, oid));
                break;
            }
            Ok(OrderOutcome::Rejected(reason)) => refusals.push(redact(&reason)),
            Ok(OrderOutcome::Resting { .. }) => {
                refusals.push("the closing order rested".to_string())
            }
            Err(reason) => refusals.push(redact(&reason)),
        }
    }
    let Some(closed) = closed else {
        panic!(
            "the position of {} {coin} could not be closed and is still open on the testnet account: {refusals:?}",
            opened.0
        )
    };
    assert!(
        (closed.0 - opened.0).abs() <= step(market),
        "closed {} of {} {coin}",
        closed.0,
        opened.0
    );

    let after_close = info::clearinghouse_state(&api, &account)
        .await
        .expect("the state of the testnet account");
    let rest = after_close
        .position(coin)
        .map_or(0.0, |position| position.szi);
    assert!(
        rest.abs() <= step(market),
        "the position is not closed: {rest} {coin} left"
    );

    let fills = info::user_fills_by_time(&api, &account, start_ms - 1_000)
        .await
        .expect("the fills of the testnet account");
    let opened_fill = fills
        .iter()
        .find(|fill| fill.oid == opened.2 && fill.side == OrderSide::Buy)
        .unwrap_or_else(|| panic!("the exchange reports a fill for the opening order"));
    let closed_fill = fills
        .iter()
        .find(|fill| fill.oid == closed.2 && fill.side == OrderSide::Sell)
        .unwrap_or_else(|| panic!("the exchange reports a fill for the closing order"));
    assert_eq!(opened_fill.coin, coin, "the opening fill belongs to {coin}");
    assert_eq!(closed_fill.coin, coin, "the closing fill belongs to {coin}");

    println!(
        "funded round trip on the testnet: {coin} long {} opened at {} and closed at {}; the exchange reports both fills",
        opened.0, opened.1, closed.1
    );
}
