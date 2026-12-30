// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Copying leveraged perpetual positions from watched Hyperliquid wallets onto the
//! user's pump.fun perps account.
//!
//! The module is closed: it owns its fill stream, its tasks, its positions book and
//! its signer, and reaches the rest of the crate only through the registration points
//! listed in `docs/superpowers/specs/2026-12-10-perps-copy-design.md`. The spot copy
//! path is not touched.
//!
//! The flow of one trade:
//!
//! ```text
//! source wallet fill (WebSocket)
//!   -> stream -> signal -> mirror -> executor -> Hyperliquid
//!                            |          |
//!                            +-> book <-+
//! ```

pub mod actions;
pub mod api;
pub mod book;
pub mod control;
pub mod error;
pub mod executor;
pub mod info;
pub mod limits;
pub mod mirror;
pub mod paper;
pub mod reconcile;
pub mod service;
pub mod signal;
pub mod signer;
pub mod state;
pub mod stream;
pub mod telemetry;
pub mod types;
pub mod wire;

use std::time::{SystemTime, UNIX_EPOCH};

/// Milliseconds since the Unix epoch; the time base of the exchange and of the book.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

/// Replace every `0x…` run of 40 or more hexadecimal digits — an address or a hash —
/// with `0x…`, so that no account address reaches a log line or an error text.
/// Shorter runs, such as a 128-bit client order id, stay as they are.
pub fn redact(text: &str) -> String {
    /// An address has 40 hexadecimal digits, a transaction hash 64.
    const MINIMUM_DIGITS: usize = 40;

    let bytes = text.as_bytes();
    let mut redacted = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        let starts_run = bytes[index] == b'0'
            && index + 1 < bytes.len()
            && (bytes[index + 1] == b'x' || bytes[index + 1] == b'X');
        if starts_run {
            let mut end = index + 2;
            while end < bytes.len() && bytes[end].is_ascii_hexdigit() {
                end += 1;
            }
            if end - (index + 2) >= MINIMUM_DIGITS {
                redacted.push_str("0x…");
                index = end;
                continue;
            }
        }
        // `index` always sits on a character boundary: every step skips whole
        // characters or ASCII digits.
        let character = text[index..].chars().next().unwrap_or_default();
        redacted.push(character);
        index += character.len_utf8();
    }
    redacted
}

/// A one-shot HTTP server for the tests: it answers a single request and hands back
/// what it received.
#[cfg(test)]
pub(crate) mod test_server {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    /// Read one HTTP request, head and body, from `socket`.
    async fn read_request(socket: &mut TcpStream) -> String {
        let mut request = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            let read = socket.read(&mut buffer).await.unwrap();
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..read]);
            let text = String::from_utf8_lossy(&request).into_owned();
            if let Some(head_end) = text.find("\r\n\r\n") {
                if request.len() >= head_end + 4 + content_length(&text[..head_end]) {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&request).into_owned()
    }

    fn content_length(head: &str) -> usize {
        for line in head.lines() {
            if let Some((name, value)) = line.split_once(':') {
                if name.trim().eq_ignore_ascii_case("content-length") {
                    return value.trim().parse::<usize>().unwrap_or(0);
                }
            }
        }
        0
    }

    /// Answer one request with `status` and `body`, and hand back the raw request.
    pub(crate) async fn serve(
        status: &'static str,
        body: &'static str,
    ) -> (String, tokio::sync::oneshot::Receiver<String>) {
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            let _ = sender.send(request);
            socket.write_all(&response).await.unwrap();
            socket.flush().await.unwrap();
        });
        (format!("http://{address}"), receiver)
    }

    /// Answer requests by the `type` of their body. `answers` lists one answer per
    /// request type, as `(type, status, body)`, and each is used once. Hands back
    /// every raw request once the last answer went out; a request of a type without
    /// an answer ends the server with `404 Not Found`.
    pub(crate) async fn serve_routed(
        answers: Vec<(&'static str, &'static str, &'static str)>,
    ) -> (String, tokio::sync::oneshot::Receiver<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let mut requests = Vec::new();
            let mut pending = answers;
            while let Ok((mut socket, _)) = listener.accept().await {
                let request = read_request(&mut socket).await;
                let kind = request_body(&request)
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let answer = pending
                    .iter()
                    .position(|(answer, ..)| *answer == kind)
                    .map(|index| pending.remove(index));
                let (status, body) = match answer {
                    Some((_, status, body)) => (status, body),
                    None => ("404 Not Found", "null"),
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.flush().await;
                requests.push(request);
                if pending.is_empty() || status == "404 Not Found" {
                    break;
                }
            }
            let _ = sender.send(requests);
        });
        (format!("http://{address}"), receiver)
    }

    /// The JSON body of a raw HTTP request.
    pub(crate) fn request_body(request: &str) -> serde_json::Value {
        let head_end = request.find("\r\n\r\n").expect("request with a head");
        serde_json::from_str(&request[head_end + 4..]).expect("request with a JSON body")
    }

    /// A client that reaches the local test server directly.
    pub(crate) fn client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .expect("test client")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDRESS: &str = "0x1234567890abcdef1234567890abcdef12345678";

    #[test]
    fn the_clock_reports_milliseconds_since_the_epoch() {
        let expected = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let now = now_ms();
        assert!((now - expected).abs() < 1_000, "{now} vs {expected}");
    }

    #[test]
    fn an_address_is_replaced_and_the_rest_of_the_text_stays() {
        let text = format!("User or API Wallet {ADDRESS} does not exist.");
        assert_eq!(redact(&text), "User or API Wallet 0x… does not exist.");
    }

    #[test]
    fn shorter_hex_runs_such_as_a_client_order_id_stay() {
        let cloid = format!("0x{}", "ab".repeat(16));
        let text = format!("order {cloid} failed");
        assert_eq!(redact(&text), text);
    }

    #[test]
    fn a_hash_is_replaced_as_well_and_an_uppercase_prefix_counts() {
        let hash = format!("0X{}", "AB".repeat(32));
        let text = format!("tx {hash} failed for {ADDRESS}");
        assert_eq!(redact(&text), "tx 0x… failed for 0x…");
    }

    #[test]
    fn text_without_an_address_is_unchanged() {
        let text = "Order must have minimum value of $10.";
        assert_eq!(redact(text), text);
        assert_eq!(redact(""), "");
        assert_eq!(redact("0x"), "0x");
    }
}
