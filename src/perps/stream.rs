// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! The WebSocket to the exchange: the fills of the watched wallets and the prices of
//! every market.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio::sync::futures::Notified;
use tokio::sync::{mpsc, watch, Notify};
use tokio::time::{Instant, MissedTickBehavior};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use super::info::parse_mids;
use super::types::SourceFill;
use super::redact;

/// How many trade ids are remembered per wallet.
const SEEN_PER_ADDRESS: usize = 4096;

/// What the stream reports.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    /// A fill that happened while the connection was up.
    Fill(SourceFill),
    /// The fills of one wallet that the exchange sends when a connection opens,
    /// oldest first. Fills that were already reported are left out.
    Snapshot { address: String, fills: Vec<SourceFill> },
    /// The mid prices of every market.
    Mids(HashMap<String, f64>),
    /// A connection is up and subscribed.
    Connected,
    /// The connection is gone; a new one follows. The text says why.
    Disconnected(String),
}

/// Where the stream connects and how it keeps the connection alive.
#[derive(Debug, Clone)]
pub struct StreamConfig {
    pub url: String,
    /// How often a ping is sent.
    pub ping_interval: Duration,
    /// How long the exchange may stay silent before the connection counts as dead.
    pub read_timeout: Duration,
    /// The first wait before a new connection; it doubles with every failure.
    pub reconnect_min: Duration,
    /// The longest wait before a new connection.
    pub reconnect_max: Duration,
}

impl StreamConfig {
    /// The timings for the exchange's own endpoint.
    pub fn new(url: impl Into<String>) -> Self {
        StreamConfig {
            url: url.into(),
            ping_interval: Duration::from_secs(15),
            read_timeout: Duration::from_secs(30),
            reconnect_min: Duration::from_secs(1),
            reconnect_max: Duration::from_secs(30),
        }
    }
}

/// Keep the stream running until `shutdown` is notified or nobody listens to `tx`.
///
/// `users` holds the wallets whose fills are wanted. A change of the list opens a
/// new connection; an empty list closes the connection and waits.
pub async fn run(config: StreamConfig, users: watch::Receiver<Vec<String>>, tx: mpsc::Sender<StreamEvent>, shutdown: Arc<Notify>) {
    run_with(config, users, tx, shutdown, |url| async move {
        crate::net::connect_ws(&url).await.map_err(|error| error.to_string())
    })
    .await
}

/// [`run`] with the connector replaced, so that tests reach a local server.
pub(crate) async fn run_with<F, Fut>(config: StreamConfig, users: watch::Receiver<Vec<String>>, tx: mpsc::Sender<StreamEvent>, shutdown: Arc<Notify>, mut connect: F)
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<WebSocketStream<MaybeTlsStream<TcpStream>>, String>>,
{
    let shutdown = shutdown.notified();
    tokio::pin!(shutdown);
    let mut session = Session {
        config,
        users,
        tx,
        seen: HashMap::new(),
        attempt: 0,
        watching: true,
        shutdown,
    };

    loop {
        let subscribers = normalize(&session.users.borrow_and_update());
        if subscribers.is_empty() {
            // Nothing to watch: stay off the network until a wallet is added.
            tokio::select! {
                _ = &mut session.shutdown => return,
                changed = session.users.changed(), if session.watching => {
                    if changed.is_err() {
                        return;
                    }
                }
            }
            continue;
        }

        let connected = tokio::select! {
            _ = &mut session.shutdown => return,
            connected = connect(session.config.url.clone()) => connected,
        };
        let stream = match connected {
            Ok(stream) => stream,
            Err(reason) => {
                if !session.send(StreamEvent::Disconnected(redact(&reason))).await {
                    return;
                }
                if !session.pause().await {
                    return;
                }
                continue;
            }
        };
        session.attempt = 0;

        match session.read(stream, &subscribers).await {
            ReadEnd::Shutdown | ReadEnd::Closed => return,
            // Connect again at once, with the new list.
            ReadEnd::SubscribersChanged => {}
            ReadEnd::Lost(reason) => {
                if !session.send(StreamEvent::Disconnected(reason)).await {
                    return;
                }
                if !session.pause().await {
                    return;
                }
            }
        }
    }
}

/// How a connection ended.
enum ReadEnd {
    /// The stream was asked to stop.
    Shutdown,
    /// Nobody listens to the events any more.
    Closed,
    /// The wallets to watch changed.
    SubscribersChanged,
    /// The connection is gone.
    Lost(String),
}

/// Everything one run of the stream keeps.
struct Session<'a, 'n> {
    config: StreamConfig,
    users: watch::Receiver<Vec<String>>,
    tx: mpsc::Sender<StreamEvent>,
    /// The trade ids that were already reported, per wallet.
    seen: HashMap<String, Seen>,
    /// How many connection attempts failed in a row.
    attempt: u32,
    /// False once the sender of the wallet list is gone: it can no longer change.
    watching: bool,
    shutdown: Pin<&'a mut Notified<'n>>,
}

impl Session<'_, '_> {
    /// Hand an event to the listener; `false` if the stream should end.
    async fn send(&mut self, event: StreamEvent) -> bool {
        tokio::select! {
            _ = &mut self.shutdown => false,
            sent = self.tx.send(event) => sent.is_ok(),
        }
    }

    /// Wait before the next connection attempt; `false` if the stream should end.
    async fn pause(&mut self) -> bool {
        let delay = backoff(self.attempt, &self.config);
        self.attempt = self.attempt.saturating_add(1);
        tokio::select! {
            _ = &mut self.shutdown => false,
            _ = tokio::time::sleep(delay) => true,
            changed = self.users.changed(), if self.watching => {
                if changed.is_err() {
                    self.watching = false;
                }
                // A new list makes the wait pointless.
                true
            }
        }
    }

    /// Subscribe, then report what the exchange sends until the connection ends.
    async fn read(&mut self, stream: WebSocketStream<MaybeTlsStream<TcpStream>>, subscribers: &[String]) -> ReadEnd {
        let (mut sink, mut source) = stream.split();
        let mut subscriptions = vec![json!({"method": "subscribe", "subscription": {"type": "allMids"}}).to_string()];
        subscriptions.extend(
            subscribers
                .iter()
                .map(|user| json!({"method": "subscribe", "subscription": {"type": "userFills", "user": user}}).to_string()),
        );
        for subscription in subscriptions {
            if sink.send(Message::Text(subscription.into())).await.is_err() {
                return ReadEnd::Lost("the subscription could not be sent".to_string());
            }
        }
        if !self.send(StreamEvent::Connected).await {
            return ReadEnd::Shutdown;
        }

        let mut ping = tokio::time::interval(self.config.ping_interval);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        ping.tick().await;
        // Every message from the exchange proves that the connection is alive; a
        // pong answers the ping.
        let mut deadline = Instant::now() + self.config.read_timeout;

        loop {
            tokio::select! {
                _ = &mut self.shutdown => return ReadEnd::Shutdown,
                changed = self.users.changed(), if self.watching => {
                    if changed.is_err() {
                        self.watching = false;
                    } else if normalize(&self.users.borrow_and_update()) != subscribers {
                        return ReadEnd::SubscribersChanged;
                    }
                }
                _ = tokio::time::sleep_until(deadline) => {
                    return ReadEnd::Lost(format!("no message for {} ms", self.config.read_timeout.as_millis()));
                }
                _ = ping.tick() => {
                    if sink.send(Message::Ping(Vec::new().into())).await.is_err() {
                        return ReadEnd::Lost("the ping could not be sent".to_string());
                    }
                }
                message = source.next() => {
                    match message {
                        Some(Ok(message)) => {
                            deadline = Instant::now() + self.config.read_timeout;
                            match message {
                                Message::Text(text) => {
                                    for event in events(&text, &mut self.seen) {
                                        if !self.send(event).await {
                                            return ReadEnd::Closed;
                                        }
                                    }
                                }
                                Message::Close(_) => return ReadEnd::Lost("the exchange closed the connection".to_string()),
                                _ => {}
                            }
                        }
                        Some(Err(error)) => return ReadEnd::Lost(redact(&error.to_string())),
                        None => return ReadEnd::Lost("the connection ended".to_string()),
                    }
                }
            }
        }
    }
}

/// The wait before connection attempt number `attempt`, counted from 0.
fn backoff(attempt: u32, config: &StreamConfig) -> Duration {
    let factor = 1u32.checked_shl(attempt).unwrap_or(u32::MAX);
    config.reconnect_min.checked_mul(factor).unwrap_or(config.reconnect_max).min(config.reconnect_max)
}

/// The wallets to watch: lower case, without blanks or duplicates.
fn normalize(users: &[String]) -> Vec<String> {
    let mut list: Vec<String> = Vec::with_capacity(users.len());
    for user in users {
        let address = user.trim().to_ascii_lowercase();
        if !address.is_empty() && !list.contains(&address) {
            list.push(address);
        }
    }
    list
}

/// The events in one text message. A message that is not JSON, or that belongs to
/// no known channel, has none.
fn events(text: &str, seen: &mut HashMap<String, Seen>) -> Vec<StreamEvent> {
    let Ok(value) = serde_json::from_str::<Value>(text) else { return Vec::new() };
    match value.get("channel").and_then(Value::as_str) {
        Some("userFills") => fill_events(&value["data"], seen),
        Some("allMids") => parse_mids(&value["data"]["mids"]).map(StreamEvent::Mids).into_iter().collect(),
        _ => Vec::new(),
    }
}

/// The fills of one message that were not reported before. A snapshot becomes one
/// event with its new fills sorted by time; every other message becomes one event
/// per new fill.
fn fill_events(data: &Value, seen: &mut HashMap<String, Seen>) -> Vec<StreamEvent> {
    let Some(user) = data.get("user").and_then(Value::as_str) else { return Vec::new() };
    let Some(fills) = data.get("fills").and_then(Value::as_array) else { return Vec::new() };
    let address = user.to_ascii_lowercase();
    let memory = seen.entry(address.clone()).or_default();
    let mut fresh = Vec::new();
    for entry in fills {
        // A fill without its numbers cannot be read; the others still count.
        let Ok(fill) = SourceFill::from_exchange_json(&address, entry) else { continue };
        if memory.insert(fill.tid) {
            fresh.push(fill);
        }
    }

    if data.get("isSnapshot").and_then(Value::as_bool).unwrap_or(false) {
        fresh.sort_by_key(|fill| fill.time_ms);
        vec![StreamEvent::Snapshot { address, fills: fresh }]
    } else {
        fresh.into_iter().map(StreamEvent::Fill).collect()
    }
}

/// The trade ids of one wallet that were already reported, oldest first.
struct Seen {
    ids: HashSet<u64>,
    order: VecDeque<u64>,
    capacity: usize,
}

impl Seen {
    fn with_capacity(capacity: usize) -> Self {
        Seen { ids: HashSet::new(), order: VecDeque::new(), capacity }
    }

    /// Remember a trade id; `false` if it was still known.
    fn insert(&mut self, tid: u64) -> bool {
        if !self.ids.insert(tid) {
            return false;
        }
        self.order.push_back(tid);
        if self.order.len() > self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.ids.remove(&oldest);
            }
        }
        true
    }
}

impl Default for Seen {
    fn default() -> Self {
        Self::with_capacity(SEEN_PER_ADDRESS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{json, Value};
    use tokio::sync::oneshot;
    use tokio::task::JoinHandle;
    use tokio_tungstenite::accept_async;
    use tokio_tungstenite::tungstenite::Message;

    const ALICE: &str = "0x1111111111111111111111111111111111111111";
    const BOB: &str = "0x2222222222222222222222222222222222222222";

    /// How long a test waits for something that must happen.
    const PATIENCE: Duration = Duration::from_secs(5);

    struct MockServer {
        url: String,
        connections: mpsc::Receiver<MockConnection>,
    }

    /// One accepted connection, after the client has sent its subscriptions.
    struct MockConnection {
        subscriptions: Vec<Value>,
        stream: WebSocketStream<TcpStream>,
    }

    /// A local WebSocket server that hands every connection to the test once the
    /// client has sent the given number of subscription messages. A connection
    /// beyond the list is refused.
    async fn mock_server(subscriptions_per_connection: &[usize]) -> MockServer {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (tx, connections) = mpsc::channel(8);
        let counts = subscriptions_per_connection.to_vec();
        tokio::spawn(async move {
            let mut served = 0;
            while let Ok((socket, _)) = listener.accept().await {
                let Some(wanted) = counts.get(served).copied() else { break };
                served += 1;
                let Ok(mut stream) = accept_async(socket).await else { continue };
                let mut subscriptions = Vec::with_capacity(wanted);
                while subscriptions.len() < wanted {
                    match stream.next().await {
                        Some(Ok(Message::Text(text))) => {
                            subscriptions.push(serde_json::from_str(&text).expect("a subscription is JSON"))
                        }
                        Some(Ok(_)) => {}
                        Some(Err(_)) | None => break,
                    }
                }
                if tx.send(MockConnection { subscriptions, stream }).await.is_err() {
                    break;
                }
            }
        });
        MockServer { url, connections }
    }

    async fn next_connection(server: &mut MockServer) -> MockConnection {
        tokio::time::timeout(PATIENCE, server.connections.recv())
            .await
            .expect("the stream connects")
            .expect("the mock server is running")
    }

    /// A connector that reaches the local mock server directly.
    async fn direct(url: String) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>, String> {
        tokio_tungstenite::connect_async(url).await.map(|(stream, _)| stream).map_err(|error| error.to_string())
    }

    fn config(url: &str, read_timeout: Duration) -> StreamConfig {
        StreamConfig {
            url: url.to_string(),
            ping_interval: Duration::from_millis(50),
            read_timeout,
            reconnect_min: Duration::from_millis(20),
            reconnect_max: Duration::from_millis(100),
        }
    }

    struct Stream {
        events: mpsc::Receiver<StreamEvent>,
        shutdown: Arc<Notify>,
        task: JoinHandle<()>,
    }

    impl Stream {
        async fn start(config: StreamConfig, users: watch::Receiver<Vec<String>>) -> Stream {
            let (tx, events) = mpsc::channel(64);
            let shutdown = Arc::new(Notify::new());
            let task = tokio::spawn(run_with(config, users, tx, shutdown.clone(), direct));
            Stream { events, shutdown, task }
        }

        async fn event(&mut self) -> StreamEvent {
            tokio::time::timeout(PATIENCE, self.events.recv()).await.expect("the stream reports an event").expect("the stream is running")
        }

        async fn stays_quiet(&mut self, for_: Duration) {
            if let Ok(event) = tokio::time::timeout(for_, self.events.recv()).await {
                panic!("the stream reported {event:?} within {for_:?}");
            }
        }

        async fn stop(self) {
            self.shutdown.notify_one();
            tokio::time::timeout(PATIENCE, self.task).await.expect("the stream ends on shutdown").expect("the stream does not panic");
        }
    }

    fn fill(tid: u64, time_ms: i64) -> Value {
        json!({
            "coin": "BTC",
            "px": "47000.0",
            "sz": "0.1",
            "side": "B",
            "time": time_ms,
            "startPosition": "0.0",
            "dir": "Open Long",
            "closedPnl": "0.0",
            "hash": "0xabc",
            "oid": tid,
            "crossed": true,
            "fee": "0.1",
            "tid": tid,
            "feeToken": "USDC"
        })
    }

    fn fill_of(address: &str, tid: u64, time_ms: i64) -> SourceFill {
        SourceFill::from_exchange_json(address, &fill(tid, time_ms)).expect("the fill parses")
    }

    fn user_fills(user: &str, is_snapshot: bool, fills: &[Value]) -> String {
        json!({"channel": "userFills", "data": {"user": user, "isSnapshot": is_snapshot, "fills": fills}}).to_string()
    }

    fn all_mids() -> Value {
        json!({"method": "subscribe", "subscription": {"type": "allMids"}})
    }

    fn user_fills_subscription(user: &str) -> Value {
        json!({"method": "subscribe", "subscription": {"type": "userFills", "user": user}})
    }

    #[tokio::test]
    async fn a_snapshot_is_reported_sorted_by_time() {
        let mut server = mock_server(&[2]).await;
        let (_users, users_rx) = watch::channel(vec![ALICE.to_string()]);
        let mut stream = Stream::start(config(&server.url, Duration::from_secs(2)), users_rx).await;

        let mut connection = next_connection(&mut server).await;
        assert_eq!(connection.subscriptions, vec![all_mids(), user_fills_subscription(ALICE)]);
        connection.stream.send(Message::text(user_fills(ALICE, true, &[fill(2, 2_000), fill(1, 1_000), fill(3, 3_000)]))).await.unwrap();

        assert_eq!(stream.event().await, StreamEvent::Connected);
        assert_eq!(
            stream.event().await,
            StreamEvent::Snapshot {
                address: ALICE.to_string(),
                fills: vec![fill_of(ALICE, 1, 1_000), fill_of(ALICE, 2, 2_000), fill_of(ALICE, 3, 3_000)],
            }
        );
        stream.stop().await;
    }

    #[tokio::test]
    async fn a_new_fill_is_reported_once_even_if_it_arrives_twice() {
        let mut server = mock_server(&[2]).await;
        let (_users, users_rx) = watch::channel(vec![ALICE.to_string()]);
        let mut stream = Stream::start(config(&server.url, Duration::from_secs(2)), users_rx).await;

        let mut connection = next_connection(&mut server).await;
        connection.stream.send(Message::text(user_fills(ALICE, false, &[fill(7, 7_000)]))).await.unwrap();
        connection.stream.send(Message::text(user_fills(ALICE, false, &[fill(7, 7_000), fill(8, 8_000)]))).await.unwrap();

        assert_eq!(stream.event().await, StreamEvent::Connected);
        assert_eq!(stream.event().await, StreamEvent::Fill(fill_of(ALICE, 7, 7_000)));
        assert_eq!(stream.event().await, StreamEvent::Fill(fill_of(ALICE, 8, 8_000)));
        stream.stays_quiet(Duration::from_millis(200)).await;
        stream.stop().await;
    }

    #[tokio::test]
    async fn a_trade_id_is_remembered_per_wallet() {
        let mut server = mock_server(&[3]).await;
        let (_users, users_rx) = watch::channel(vec![ALICE.to_string(), BOB.to_string()]);
        let mut stream = Stream::start(config(&server.url, Duration::from_secs(2)), users_rx).await;

        let mut connection = next_connection(&mut server).await;
        assert_eq!(connection.subscriptions, vec![all_mids(), user_fills_subscription(ALICE), user_fills_subscription(BOB)]);
        connection.stream.send(Message::text(user_fills(ALICE, false, &[fill(9, 9_000)]))).await.unwrap();
        connection.stream.send(Message::text(user_fills(BOB, false, &[fill(9, 9_000)]))).await.unwrap();

        assert_eq!(stream.event().await, StreamEvent::Connected);
        assert_eq!(stream.event().await, StreamEvent::Fill(fill_of(ALICE, 9, 9_000)));
        assert_eq!(stream.event().await, StreamEvent::Fill(fill_of(BOB, 9, 9_000)));
        stream.stop().await;
    }

    #[tokio::test]
    async fn after_a_reconnect_known_fills_are_not_repeated_and_unknown_ones_are_caught_up() {
        let mut server = mock_server(&[2, 2]).await;
        let (_users, users_rx) = watch::channel(vec![ALICE.to_string()]);
        let mut stream = Stream::start(config(&server.url, Duration::from_secs(2)), users_rx).await;

        let mut first = next_connection(&mut server).await;
        first.stream.send(Message::text(user_fills(ALICE, true, &[fill(1, 1_000), fill(2, 2_000)]))).await.unwrap();
        first.stream.send(Message::text(user_fills(ALICE, false, &[fill(3, 3_000)]))).await.unwrap();
        assert_eq!(stream.event().await, StreamEvent::Connected);
        assert_eq!(
            stream.event().await,
            StreamEvent::Snapshot { address: ALICE.to_string(), fills: vec![fill_of(ALICE, 1, 1_000), fill_of(ALICE, 2, 2_000)] }
        );
        assert_eq!(stream.event().await, StreamEvent::Fill(fill_of(ALICE, 3, 3_000)));
        first.stream.close(None).await.unwrap();
        assert!(matches!(stream.event().await, StreamEvent::Disconnected(_)));

        let mut second = next_connection(&mut server).await;
        second.stream.send(Message::text(user_fills(ALICE, true, &[fill(5, 5_000), fill(3, 3_000), fill(4, 4_000)]))).await.unwrap();
        assert_eq!(stream.event().await, StreamEvent::Connected);
        assert_eq!(
            stream.event().await,
            StreamEvent::Snapshot { address: ALICE.to_string(), fills: vec![fill_of(ALICE, 4, 4_000), fill_of(ALICE, 5, 5_000)] }
        );
        stream.stop().await;
    }

    #[tokio::test]
    async fn prices_are_reported_from_the_mid_channel() {
        let mut server = mock_server(&[2]).await;
        let (_users, users_rx) = watch::channel(vec![ALICE.to_string()]);
        let mut stream = Stream::start(config(&server.url, Duration::from_secs(2)), users_rx).await;

        let mut connection = next_connection(&mut server).await;
        let mids = json!({"channel": "allMids", "data": {"mids": {"BTC": "47057.5", "@1": "6.06025", "ETH": "1449.85", "xyz:XYZ100": "100.0"}}});
        connection.stream.send(Message::text(mids.to_string())).await.unwrap();

        assert_eq!(stream.event().await, StreamEvent::Connected);
        match stream.event().await {
            StreamEvent::Mids(prices) => {
                assert_eq!(prices.len(), 2);
                assert_eq!(prices.get("BTC"), Some(&47_057.5));
                assert_eq!(prices.get("ETH"), Some(&1_449.85));
            }
            other => panic!("expected prices, got {other:?}"),
        }
        stream.stop().await;
    }

    #[tokio::test]
    async fn a_closed_connection_is_reported_and_then_reopened() {
        let mut server = mock_server(&[2, 2]).await;
        let (_users, users_rx) = watch::channel(vec![ALICE.to_string()]);
        let mut stream = Stream::start(config(&server.url, Duration::from_secs(2)), users_rx).await;

        let mut first = next_connection(&mut server).await;
        assert_eq!(stream.event().await, StreamEvent::Connected);
        first.stream.close(None).await.unwrap();
        assert!(matches!(stream.event().await, StreamEvent::Disconnected(_)));

        let second = next_connection(&mut server).await;
        assert_eq!(second.subscriptions, vec![all_mids(), user_fills_subscription(ALICE)]);
        assert_eq!(stream.event().await, StreamEvent::Connected);
        stream.stop().await;
    }

    #[tokio::test]
    async fn a_connection_stays_up_while_it_answers_pings_and_is_reopened_when_it_stops() {
        let mut server = mock_server(&[2, 2]).await;
        let (_users, users_rx) = watch::channel(vec![ALICE.to_string()]);
        let mut stream = Stream::start(config(&server.url, Duration::from_millis(200)), users_rx).await;

        let mut first = next_connection(&mut server).await;
        assert_eq!(stream.event().await, StreamEvent::Connected);

        // Reading the socket answers the client's pings.
        let (stop_answering, stopped) = oneshot::channel::<()>();
        let silent = tokio::spawn(async move {
            let mut stopped = stopped;
            loop {
                tokio::select! {
                    _ = &mut stopped => break,
                    message = first.stream.next() => { if message.is_none() { break; } }
                }
            }
            first.stream
        });
        // Three times the read timeout: only the pongs keep the connection alive.
        stream.stays_quiet(Duration::from_millis(600)).await;

        // The connection stays open but silent: no pong, no data.
        let _held_open = silent;
        stop_answering.send(()).unwrap();
        assert!(matches!(stream.event().await, StreamEvent::Disconnected(_)));
        let _second = next_connection(&mut server).await;
        assert_eq!(stream.event().await, StreamEvent::Connected);
        stream.stop().await;
    }

    #[tokio::test]
    async fn a_changed_subscriber_list_opens_a_new_connection_with_the_new_list() {
        let mut server = mock_server(&[2, 2]).await;
        let (users, users_rx) = watch::channel(vec![ALICE.to_string()]);
        let mut stream = Stream::start(config(&server.url, Duration::from_secs(2)), users_rx).await;

        let first = next_connection(&mut server).await;
        assert_eq!(first.subscriptions, vec![all_mids(), user_fills_subscription(ALICE)]);
        assert_eq!(stream.event().await, StreamEvent::Connected);

        users.send(vec![BOB.to_string()]).unwrap();
        let mut second = next_connection(&mut server).await;
        assert_eq!(second.subscriptions, vec![all_mids(), user_fills_subscription(BOB)]);
        // The change is not a failure: the next event is the new connection.
        assert_eq!(stream.event().await, StreamEvent::Connected);
        second.stream.send(Message::text(user_fills(BOB, true, &[fill(1, 1_000)]))).await.unwrap();
        assert_eq!(stream.event().await, StreamEvent::Snapshot { address: BOB.to_string(), fills: vec![fill_of(BOB, 1, 1_000)] });
        stream.stop().await;
    }

    #[tokio::test]
    async fn a_list_that_changes_only_in_spelling_keeps_the_connection() {
        let mut server = mock_server(&[2]).await;
        let (users, users_rx) = watch::channel(vec![ALICE.to_string()]);
        let mut stream = Stream::start(config(&server.url, Duration::from_secs(2)), users_rx).await;

        let mut connection = next_connection(&mut server).await;
        assert_eq!(connection.subscriptions, vec![all_mids(), user_fills_subscription(ALICE)]);
        assert_eq!(stream.event().await, StreamEvent::Connected);

        users.send(vec![format!("  {}  ", ALICE.to_uppercase())]).unwrap();
        connection.stream.send(Message::text(user_fills(ALICE, false, &[fill(1, 1_000)]))).await.unwrap();
        assert_eq!(stream.event().await, StreamEvent::Fill(fill_of(ALICE, 1, 1_000)));
        // No second connection was opened.
        assert!(tokio::time::timeout(Duration::from_millis(200), server.connections.recv()).await.is_err());
        stream.stop().await;
    }

    #[tokio::test]
    async fn an_empty_list_waits_for_a_wallet_before_it_connects() {
        let mut server = mock_server(&[2]).await;
        let (users, users_rx) = watch::channel(Vec::new());
        let mut stream = Stream::start(config(&server.url, Duration::from_secs(2)), users_rx).await;
        assert!(tokio::time::timeout(Duration::from_millis(200), server.connections.recv()).await.is_err());

        users.send(vec![ALICE.to_string()]).unwrap();
        let connection = next_connection(&mut server).await;
        assert_eq!(connection.subscriptions, vec![all_mids(), user_fills_subscription(ALICE)]);
        assert_eq!(stream.event().await, StreamEvent::Connected);
        stream.stop().await;
    }

    #[tokio::test]
    async fn messages_that_are_not_fills_or_prices_are_ignored() {
        let mut server = mock_server(&[2]).await;
        let (_users, users_rx) = watch::channel(vec![ALICE.to_string()]);
        let mut stream = Stream::start(config(&server.url, Duration::from_secs(2)), users_rx).await;

        let mut connection = next_connection(&mut server).await;
        for message in [
            "Websocket connection established.".to_string(),
            json!({"channel": "subscriptionResponse", "data": {"method": "subscribe", "subscription": {"type": "allMids"}}}).to_string(),
            json!({"channel": "error", "data": "Unknown subscription"}).to_string(),
            json!({"channel": "userFills", "data": {"isSnapshot": false, "fills": []}}).to_string(),
            json!({"channel": "userFills", "data": {"user": ALICE, "isSnapshot": false, "fills": [{"coin": "BTC"}]}}).to_string(),
            json!({"channel": "allMids", "data": {"mids": {"BTC": "not-a-number"}}}).to_string(),
            "{ not json".to_string(),
        ] {
            connection.stream.send(Message::text(message)).await.unwrap();
        }
        connection.stream.send(Message::Binary(Vec::new().into())).await.unwrap();
        connection.stream.send(Message::text(user_fills(ALICE, false, &[fill(1, 1_000)]))).await.unwrap();

        assert_eq!(stream.event().await, StreamEvent::Connected);
        assert_eq!(stream.event().await, StreamEvent::Fill(fill_of(ALICE, 1, 1_000)));
        stream.stays_quiet(Duration::from_millis(200)).await;
        stream.stop().await;
    }

    #[tokio::test]
    async fn a_connection_that_cannot_be_opened_is_reported_and_the_stream_ends_on_shutdown() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        drop(listener);
        let (_users, users_rx) = watch::channel(vec![ALICE.to_string()]);
        let mut stream = Stream::start(config(&url, Duration::from_secs(2)), users_rx).await;
        assert!(matches!(stream.event().await, StreamEvent::Disconnected(_)));
        stream.stop().await;
    }

    #[tokio::test]
    async fn the_stream_ends_when_nobody_listens_any_more() {
        let mut server = mock_server(&[2]).await;
        let (_users, users_rx) = watch::channel(vec![ALICE.to_string()]);
        let Stream { events, shutdown, task } = Stream::start(config(&server.url, Duration::from_secs(2)), users_rx).await;

        let mut connection = next_connection(&mut server).await;
        drop(events);
        connection.stream.send(Message::text(user_fills(ALICE, false, &[fill(1, 1_000)]))).await.unwrap();
        tokio::time::timeout(PATIENCE, task).await.expect("the stream ends").expect("the stream does not panic");
        drop(shutdown);
    }

    #[test]
    fn the_memory_of_seen_fills_is_bounded() {
        let mut seen = Seen::with_capacity(2);
        assert!(seen.insert(1));
        assert!(!seen.insert(1));
        assert!(seen.insert(2));
        assert!(seen.insert(3)); // forgets the oldest, 1
        assert!(seen.insert(1)); // forgets 2
        assert!(seen.insert(2)); // forgets 3
        assert!(!seen.insert(1));
        assert!(!seen.insert(2));
    }

    #[test]
    fn the_default_timings_leave_room_for_a_pong_and_notice_a_dead_connection_quickly() {
        let config = StreamConfig::new("wss://api.hyperliquid.xyz/ws");
        assert_eq!(config.url, "wss://api.hyperliquid.xyz/ws");
        assert!(config.ping_interval < config.read_timeout);
        assert!(config.read_timeout <= Duration::from_secs(30));
        assert!(config.reconnect_min > Duration::ZERO);
        assert!(config.reconnect_min <= config.reconnect_max);
    }
}
