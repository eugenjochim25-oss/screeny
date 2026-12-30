// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! The HTTP client for the exchange's info and exchange endpoints.

use std::time::Duration;

use serde::Serialize;

use super::actions::ExchangeRequest;
use super::error::ApiError;
use super::redact;

/// Ceiling on a whole request. An order that waits longer than this is stale.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Ceiling on establishing the connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How much of an error body is kept.
const BODY_LIMIT: usize = 200;

/// The two networks of the exchange.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Network {
    Mainnet,
    Testnet,
}

impl Network {
    /// The address of the read-only info endpoint.
    pub fn info_url(self) -> &'static str {
        match self {
            Network::Mainnet => "https://api.hyperliquid.xyz/info",
            Network::Testnet => "https://api.hyperliquid-testnet.xyz/info",
        }
    }

    /// The address of the signed exchange endpoint.
    pub fn exchange_url(self) -> &'static str {
        match self {
            Network::Mainnet => "https://api.hyperliquid.xyz/exchange",
            Network::Testnet => "https://api.hyperliquid-testnet.xyz/exchange",
        }
    }

    /// The address of the WebSocket.
    pub fn ws_url(self) -> &'static str {
        match self {
            Network::Mainnet => "wss://api.hyperliquid.xyz/ws",
            Network::Testnet => "wss://api.hyperliquid-testnet.xyz/ws",
        }
    }

    /// Whether signatures for this network carry the mainnet source letter.
    pub fn is_mainnet(self) -> bool {
        matches!(self, Network::Mainnet)
    }

    /// The configured name.
    pub fn as_str(self) -> &'static str {
        match self {
            Network::Mainnet => "mainnet",
            Network::Testnet => "testnet",
        }
    }

    /// Read the configured name; `None` for anything else.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "mainnet" => Some(Network::Mainnet),
            "testnet" => Some(Network::Testnet),
            _ => None,
        }
    }
}

/// The HTTP client of one network.
pub struct HyperliquidApi {
    client: reqwest::Client,
    network: Network,
    info_url: String,
    exchange_url: String,
}

impl HyperliquidApi {
    /// A client for the official endpoints of `network`.
    pub fn new(network: Network) -> Self {
        let client = crate::net::client_builder()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .tcp_nodelay(true)
            .pool_idle_timeout(Duration::from_secs(90))
            .build()
            .unwrap_or_else(|_| crate::net::client());
        Self::with_client(network, network.info_url(), network.exchange_url(), client)
    }

    /// A client for other endpoints; the tests point it at a local server.
    pub(crate) fn with_client(
        network: Network,
        info_url: &str,
        exchange_url: &str,
        client: reqwest::Client,
    ) -> Self {
        HyperliquidApi {
            client,
            network,
            info_url: info_url.to_string(),
            exchange_url: exchange_url.to_string(),
        }
    }

    /// The network this client talks to.
    pub fn network(&self) -> Network {
        self.network
    }

    /// Ask the info endpoint.
    pub async fn info(&self, body: serde_json::Value) -> Result<serde_json::Value, ApiError> {
        self.post(&self.info_url, &body).await
    }

    /// Send a signed action to the exchange endpoint.
    pub async fn exchange(
        &self,
        request: &ExchangeRequest<'_>,
    ) -> Result<serde_json::Value, ApiError> {
        self.post(&self.exchange_url, request).await
    }

    /// Post `body` as JSON and read the answer as JSON.
    async fn post<T: Serialize + ?Sized>(
        &self,
        url: &str,
        body: &T,
    ) -> Result<serde_json::Value, ApiError> {
        let response = self
            .client
            .post(url)
            .json(body)
            .send()
            .await
            .map_err(|error| ApiError::Transport(redact(&error.to_string())))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|error| ApiError::Transport(redact(&error.to_string())))?;
        if !status.is_success() {
            return Err(ApiError::Status {
                code: status.as_u16(),
                body: clip(&redact(&text)),
            });
        }
        serde_json::from_str(&text)
            .map_err(|error| ApiError::Body(redact(&format!("{error}: {}", clip(&redact(&text))))))
    }
}

/// Keep at most `BODY_LIMIT` characters of `text`.
fn clip(text: &str) -> String {
    if text.chars().count() <= BODY_LIMIT {
        return text.to_string();
    }
    let mut clipped: String = text.chars().take(BODY_LIMIT).collect();
    clipped.push('…');
    clipped
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::perps::actions::{
        Action, ActionKind, Grouping, OrderAction, OrderType, OrderWire,
    };
    use crate::perps::signer::Signature;
    use crate::perps::test_server::{client, request_body, serve};

    const ADDRESS: &str = "0x1234567890abcdef1234567890abcdef12345678";

    fn api_for(url: &str) -> HyperliquidApi {
        HyperliquidApi::with_client(
            Network::Testnet,
            &format!("{url}/info"),
            &format!("{url}/exchange"),
            client(),
        )
    }

    #[test]
    fn the_mainnet_endpoints_are_the_official_ones() {
        assert_eq!(
            Network::Mainnet.info_url(),
            "https://api.hyperliquid.xyz/info"
        );
        assert_eq!(
            Network::Mainnet.exchange_url(),
            "https://api.hyperliquid.xyz/exchange"
        );
        assert_eq!(Network::Mainnet.ws_url(), "wss://api.hyperliquid.xyz/ws");
        assert!(Network::Mainnet.is_mainnet());
    }

    #[test]
    fn the_testnet_endpoints_are_the_official_ones() {
        assert_eq!(
            Network::Testnet.info_url(),
            "https://api.hyperliquid-testnet.xyz/info"
        );
        assert_eq!(
            Network::Testnet.exchange_url(),
            "https://api.hyperliquid-testnet.xyz/exchange"
        );
        assert_eq!(
            Network::Testnet.ws_url(),
            "wss://api.hyperliquid-testnet.xyz/ws"
        );
        assert!(!Network::Testnet.is_mainnet());
    }

    #[test]
    fn a_network_is_read_from_its_configured_name() {
        assert_eq!(Network::parse("mainnet"), Some(Network::Mainnet));
        assert_eq!(Network::parse("testnet"), Some(Network::Testnet));
        assert_eq!(Network::parse(" Testnet "), Some(Network::Testnet));
        assert_eq!(Network::parse("live"), None);
        assert_eq!(Network::Mainnet.as_str(), "mainnet");
        assert_eq!(Network::Testnet.as_str(), "testnet");
    }

    #[test]
    fn a_new_client_belongs_to_its_network() {
        assert_eq!(HyperliquidApi::new(Network::Mainnet).network(), Network::Mainnet);
        assert_eq!(HyperliquidApi::new(Network::Testnet).network(), Network::Testnet);
    }

    #[tokio::test]
    async fn an_info_request_is_posted_as_json_and_the_answer_is_returned() {
        let (url, request) = serve("200 OK", r#"{"BTC":"1.0"}"#).await;
        let answer = api_for(&url)
            .info(serde_json::json!({"type": "allMids", "dex": ""}))
            .await
            .unwrap();
        assert_eq!(answer, serde_json::json!({"BTC": "1.0"}));

        let request = request.await.unwrap();
        assert!(request.starts_with("POST /info HTTP/1.1\r\n"), "{request}");
        assert!(
            request
                .to_ascii_lowercase()
                .contains("content-type: application/json\r\n"),
            "{request}"
        );
        assert_eq!(
            request_body(&request),
            serde_json::json!({"type": "allMids", "dex": ""})
        );
    }

    #[tokio::test]
    async fn an_exchange_request_carries_the_action_nonce_and_signature() {
        let (url, request) = serve(
            "200 OK",
            r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"filled":{"totalSz":"0.001","avgPx":"47000.0","oid":7}}]}}}"#,
        )
        .await;
        let action = Action::Order(OrderAction {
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
        });
        let signed = ExchangeRequest {
            action: &action,
            nonce: 1_700_000_000_000,
            signature: Signature {
                r: "0x11".to_string(),
                s: "0x22".to_string(),
                v: 27,
            },
            vault_address: None,
            expires_after: None,
        };
        let answer = api_for(&url).exchange(&signed).await.unwrap();
        assert_eq!(answer["status"], "ok");

        let request = request.await.unwrap();
        assert!(
            request.starts_with("POST /exchange HTTP/1.1\r\n"),
            "{request}"
        );
        let body = request_body(&request);
        assert_eq!(body["action"]["type"], "order");
        assert_eq!(body["action"]["orders"][0]["p"], "47000");
        assert_eq!(body["nonce"], serde_json::json!(1_700_000_000_000u64));
        assert_eq!(
            body["signature"],
            serde_json::json!({"r": "0x11", "s": "0x22", "v": 27})
        );
        assert!(body["vaultAddress"].is_null());
        assert!(body["expiresAfter"].is_null());
    }

    #[tokio::test]
    async fn a_gateway_error_is_reported_with_its_status() {
        let (url, _request) = serve("502 Bad Gateway", "<html>bad gateway</html>").await;
        let error = api_for(&url)
            .info(serde_json::json!({"type": "meta"}))
            .await
            .unwrap_err();
        assert_eq!(
            error,
            ApiError::Status {
                code: 502,
                body: "<html>bad gateway</html>".to_string()
            }
        );
    }

    #[tokio::test]
    async fn an_error_body_is_shortened_and_freed_of_addresses() {
        let long = format!(
            "User or API Wallet {ADDRESS} does not exist. {}",
            "x".repeat(500)
        );
        let (url, _request) = serve(
            "422 Unprocessable Entity",
            Box::leak(long.into_boxed_str()),
        )
        .await;
        let error = api_for(&url)
            .info(serde_json::json!({"type": "meta"}))
            .await
            .unwrap_err();
        match error {
            ApiError::Status { code, body } => {
                assert_eq!(code, 422);
                assert!(
                    body.starts_with("User or API Wallet 0x… does not exist. xxx"),
                    "{body}"
                );
                assert!(!body.contains(ADDRESS), "{body}");
                assert!(body.chars().count() <= BODY_LIMIT + 1, "{body}");
            }
            other => panic!("expected a status error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_answer_that_is_not_json_is_reported_without_the_address_it_contains() {
        let text = format!("User or API Wallet {ADDRESS} does not exist.");
        let (url, _request) = serve("200 OK", Box::leak(text.into_boxed_str())).await;
        let error = api_for(&url)
            .info(serde_json::json!({"type": "meta"}))
            .await
            .unwrap_err();
        let shown = error.to_string();
        assert!(shown.contains("0x…"), "{shown}");
        assert!(!shown.contains(ADDRESS), "{shown}");
        assert!(matches!(error, ApiError::Body(_)), "{error:?}");
    }

    #[tokio::test]
    async fn an_unreachable_exchange_is_a_transport_error() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let error = api_for(&format!("http://{address}"))
            .info(serde_json::json!({"type": "meta"}))
            .await
            .unwrap_err();
        assert!(matches!(error, ApiError::Transport(_)), "{error:?}");
    }
}
