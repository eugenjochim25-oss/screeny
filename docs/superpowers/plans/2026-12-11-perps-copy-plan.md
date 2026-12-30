# Perps-Kopie (Hyperliquid) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Screeny kopiert gehebelte BTC/ETH/SOL-Positionen von beobachteten Hyperliquid-Wallets auf das pump.fun-Perps-Konto des Nutzers und schließt sie, wenn die Quelle schließt.

**Architecture:** Ein abgeschlossenes Modul `src/perps/` mit reinen Logikteilen (`wire`, `signal`, `mirror`, `limits`), einem Signierer nach dem Schema des offiziellen Python-SDK, einem HTTP-/WebSocket-Client, einem eigenen SQLite-Buch (`perps.db`) und einem Dienst, der alles verdrahtet. Der Spot-Copy-Pfad bleibt unverändert; angedockt wird nur über Registrierungszeilen.

**Tech Stack:** Rust 1.98.1, tokio, reqwest 0.13 (rustls), tokio-tungstenite 0.30, rusqlite 0.41 (r2d2), serde/serde_json, alloy 2.5 (nur innerhalb von `src/chains/evm`; `crate::chains::evm::primitives` reicht Keccak-256, Hexadezimal und einen lokalen Schlüssel als Bytes und Text weiter), `rmp-serde` (neu), axum (Webserver).

## Global Constraints

- Entwurf: `docs/superpowers/specs/2026-12-10-perps-copy-design.md` ist verbindlich.
- Testgetrieben: jeder Test wird zuerst geschrieben und rot gesehen, bevor die Implementierung entsteht.
- Kein Commit und kein Push ohne Auftrag des Nutzers. Die Schritte „Commit“ entfallen deshalb; jede Aufgabe endet mit `cargo build --lib` (Exit 0) und grünen Tests der Aufgabe.
- Live bleibt aus: `[perps] enabled = false`, neue Aufgaben immer im Modus `paper`. Kein Eingriff in den laufenden Bot, keine Änderung an Helius-Dateien oder Aufgaben.
- Geheimnisse: Der Schlüssel des API-Wallets wird nie protokolliert und nie von der API zurückgegeben. Adressen des Nutzers (Konto, API-Wallet) erscheinen nicht in Protokollen; Fehlermeldungen der Börse werden vor dem Protokollieren von `0x…`-Adressen befreit.
- Zahlen auf der Leitung sind Zeichenketten mit höchstens 8 Nachkommastellen, ohne Exponent und ohne nachgestellte Nullen.
- Preise: 5 signifikante Stellen und höchstens `6 − szDecimals` Nachkommastellen. Größen: auf `szDecimals` abgerundet.
- Orders unter 10 USDC Wert werden nicht gesendet.
- Bestehende Muster: `config_struct!` für Konfiguration, `StoreSpec` im Katalog, `Service`-Trait, Routen mit `store_gate`.
- Ausgabe an den Nutzer auf Deutsch, Bezeichner im Code auf Englisch.

---

## Dateistruktur

| Datei | Verantwortung |
| --- | --- |
| `src/perps/mod.rs` | Modul-Dokumentation, `pub mod`-Liste, gemeinsame Hilfsfunktionen (`now_ms`, `redact`) |
| `src/perps/types.rs` | `OrderSide`, `PositionSide`, `SourceFill`, `SignalKind`, `SourceSignal`, `PerpsTask`, `PerpsPosition`, `OurFill`, `PositionStatus`, JSON-Parser für Fills |
| `src/perps/wire.rs` | `float_to_wire`, `round_price`, `round_size_down`, `marketable_price` |
| `src/perps/signal.rs` | `classify` |
| `src/perps/mirror.rs` | `Limits`, `MirrorInput`, `Step`, `SkipReason`, `decide` |
| `src/perps/actions.rs` | `OrderAction`, `UpdateLeverageAction`, `Action`, `ExchangeRequest`, Antwortparser |
| `src/perps/signer.rs` | `AgentSigner`, `Signature`, `SignerError` |
| `src/perps/api.rs` | `Network`, `HyperliquidApi`, `ApiError` |
| `src/perps/info.rs` | `MarketInfo`, `ExchangePosition`, `AccountState`, Abfragen und Parser |
| `src/perps/state.rs` | `SharedState`: Märkte, Mittelkurse, Quell-Zustände, eigener Kontozustand |
| `src/perps/stream.rs` | `StreamEvent`, `StreamConfig`, `run` |
| `src/perps/book.rs` | `PerpsBook` (SQLite), Schema |
| `src/perps/limits.rs` | `Guards` (technischer Schalter) |
| `src/perps/executor.rs` | `Exchange`-Trait, `LiveExecutor`, `run_steps` |
| `src/perps/paper.rs` | `run_paper` |
| `src/perps/reconcile.rs` | Abgleich Buch ↔ Börse, verwaiste Positionen |
| `src/perps/telemetry.rs` | Latenzring, p50/p95 |
| `src/perps/control.rs` | Regeln für Aufgaben (prüfen, anlegen, Moduswechsel) |
| `src/perps/service.rs` | `PerpsService` |
| `src/config/schemas/perps.rs` | `[perps]` |
| `src/webserver/routes/perps.rs` | API |
| `src/webserver/…/perps` | Seite `/perps` |
| `tests/fixtures/perps/` | Testvektoren und aufgezeichnete Antworten |

---

### Task 1: Grundtypen, Zahlenformat, Signalklassifikation

**Files:**
- Create: `src/perps/mod.rs`, `src/perps/types.rs`, `src/perps/wire.rs`, `src/perps/signal.rs`
- Modify: `src/lib.rs` (`pub mod perps;`)
- Test: Unit-Tests in den neuen Dateien

**Interfaces:**
- Consumes: `crate::trader::paper::TradingMode`
- Produces:
  - `OrderSide { Buy, Sell }` mit `from_exchange(&str) -> Option<Self>`, `as_exchange(self) -> &'static str`, `sign(self) -> f64`
  - `PositionSide { Long, Short }` mit `from_signed(f64) -> Option<Self>`, `sign(self) -> f64`
  - `SourceFill { address: String, tid: u64, oid: u64, coin: String, side: OrderSide, px: f64, sz: f64, start_position: f64, time_ms: i64, dir: String, hash: String, liquidation: bool }`, `SourceFill::from_exchange_json(user: &str, value: &serde_json::Value) -> Result<Self, String>`
  - `SignalKind { Open, Increase, Decrease, Close, Flip }`, `SourceSignal { address, fill, kind, before, after }`
  - `pub fn classify(fill: &SourceFill) -> SourceSignal`
  - `pub fn float_to_wire(value: f64) -> String`
  - `pub fn round_price(px: f64, sz_decimals: u8) -> f64`
  - `pub fn round_size_down(sz: f64, sz_decimals: u8) -> f64`
  - `pub fn marketable_price(mid: f64, side: OrderSide, slippage: f64, sz_decimals: u8) -> f64`

- [ ] **Step 1: Tests schreiben** (`wire`): `float_to_wire(47000.0) == "47000"`, `(0.001) == "0.001"`, `(57.83) == "57.83"`, `(1.0/3.0) == "0.33333333"`, `(-0.0) == "0"`, `(123456789.0) == "123456789"`; `round_price(46948.53, 5) == 46949.0`, `round_price(1449.556, 4) == 1449.6`, `round_price(58.16953, 2) == 58.17`; `round_size_down(0.001239, 5) == 0.00123`, `round_size_down(0.29, 2) == 0.29`, `round_size_down(0.8619, 2) == 0.86`; `marketable_price(46948.5, Buy, 0.003, 5) == 47089.0`, `marketable_price(58.17, Sell, 0.01, 2) == 57.588`.
- [ ] **Step 2: Rot sehen:** `cargo nextest run -E 'test(/perps::wire/)'` → Exit 101 (Modul fehlt).
- [ ] **Step 3: `wire` implementieren.** `float_to_wire`: `{:.8}` formatieren, Nullen und Punkt am Ende entfernen, `-0` zu `0`. `round_price`: auf 5 signifikante Stellen über `format!("{:.4e}")` und zurück, dann auf `6 − sz_decimals` Stellen runden. `round_size_down`: `floor(x · 10^d + 1e-9) / 10^d`. `marketable_price`: `mid · (1 ± slippage)` mit Kauf nach oben, Verkauf nach unten, dann `round_price`.
- [ ] **Step 4: Grün sehen** (gleicher Befehl).
- [ ] **Step 5: Tests schreiben** (`signal`): Tabelle der Fälle — Kauf ab 0 → `Open`, `after > 0`; Verkauf ab 0 → `Open`, `after < 0`; Kauf ab `+1` → `Increase`; Verkauf `0.4` ab `+1` → `Decrease`; Verkauf `1` ab `+1` → `Close`; Verkauf `2` ab `+1` → `Flip`; Kauf `1` ab `−1` → `Close`; Kauf `2` ab `−1` → `Flip`; Verkauf `1` ab `−1` → `Increase`; `startPosition "0.00000"` mit `sz "0.001"` → `Open`. Dazu `SourceFill::from_exchange_json` mit einem aufgezeichneten Fill (Zahlen als Zeichenketten).
- [ ] **Step 6: Rot sehen** (`cargo nextest run -E 'test(/perps::signal/)'`), dann `types` und `signal` implementieren, dann grün.
- [ ] **Step 7: `cargo build --lib`** → Exit 0.

### Task 2: Aktionen und Signierer

**Files:**
- Create: `src/perps/actions.rs`, `src/perps/signer.rs`
- Modify: `Cargo.toml` (`rmp-serde`), `src/perps/mod.rs`
- Test: `tests/fixtures/perps/hl_signing_vectors.json` (aus `vectors/hl_signing_vectors.json` des Forschungsordners kopieren), Unit-Tests in `signer.rs`

**Interfaces:**
- Consumes: `crate::chains::evm::primitives` (`keccak256`, `hex_encode`, `hex_decode`, `LocalKey`), `wire::float_to_wire`
- Produces:
  - `Tif { Ioc, Alo, Gtc }`, `OrderType { limit: LimitTif }`, `OrderWire { a: u32, b: bool, p: String, s: String, r: bool, t: OrderType, c: Option<String> }`
  - `OrderAction { kind: ActionKind::Order (serde „type“), orders: Vec<OrderWire>, grouping: Grouping::Na }`
  - `UpdateLeverageAction { kind: ActionKind::UpdateLeverage, asset: u32, is_cross: bool (serde „isCross“), leverage: u32 }`
  - `enum Action { Order(OrderAction), UpdateLeverage(UpdateLeverageAction) }` mit `fn msgpack(&self) -> Vec<u8>`, `fn action_hash(&self, nonce: u64, vault: Option<[u8; 20]>, expires_after: Option<u64>) -> [u8; 32]`
  - `Signature { r: String, s: String, v: u8 }`; `ExchangeRequest<'a> { action: &'a Action, nonce: u64, signature: Signature, vault_address: Option<String>, expires_after: Option<u64> }`
  - `AgentSigner::from_hex(&str) -> Result<Self, SignerError>`, `address_hex(&self) -> String`, `sign_l1(&self, action: &Action, nonce: u64, vault: Option<[u8; 20]>, expires_after: Option<u64>, is_mainnet: bool) -> Result<Signature, SignerError>`
  - `enum OrderOutcome { Filled { total_sz: f64, avg_px: f64, oid: u64 }, Resting { oid: u64 }, Rejected(String) }`, `fn parse_exchange_response(value: &serde_json::Value) -> Result<Vec<OrderOutcome>, String>`

- [ ] **Step 1: `rmp-serde` eintragen** und `cargo fetch` ausführen.
- [ ] **Step 2: Tests schreiben.** Für jeden der sechs Vektoren: Aktion aus dem Vektor-JSON deserialisieren, `msgpack()` gleich `msgpack_hex`, `action_hash` gleich `action_hash`, Signatur gleich (r/s als 32-Byte-Werte vergleichen, v als Zahl). Zusätzlich: `from_hex` lehnt Schlüssel ohne `0x`, mit falscher Länge und mit Nicht-Hex-Zeichen ab; abgeleitete Adresse gleich `signer` des Vektors. `parse_exchange_response` für `filled`, `resting`, `error` in `statuses`, für `{"status":"err","response":"…"}` und für fehlendes `status`.
- [ ] **Step 3: Rot sehen** (`cargo nextest run -E 'test(/perps::signer/)'`).
- [ ] **Step 4: Implementieren.** MessagePack über `rmp_serde::Serializer::new(&mut buf).with_struct_map()`; Hash = Keccak-256 über `msgpack ‖ nonce(8, BE) ‖ (0x00 | 0x01 ‖ 20 Byte) ‖ (0x00 ‖ expires(8, BE) falls gesetzt)`; Phantom-Agent `{"source": "a" | "b", "connectionId": hash}`; EIP-712-Domain `{name: "Exchange", version: "1", chainId: 1337, verifyingContract: 0x0}`; Typ `Agent(string source, bytes32 connectionId)`; Digest signieren; `v` = 27/28.
- [ ] **Step 5: Grün sehen.** Danach `cargo build --lib`.

### Task 3: HTTP-Client, Info-Abfragen, Zustandsspeicher

**Files:**
- Create: `src/perps/api.rs`, `src/perps/info.rs`, `src/perps/state.rs`
- Modify: `src/perps/mod.rs`
- Test: `tests/fixtures/perps/meta.json`, `clearinghouse.json`, `mids.json` (gekürzte Aufzeichnungen), Unit-Tests in `info.rs`

**Interfaces:**
- Consumes: `actions::ExchangeRequest`, `types::SourceFill`
- Produces:
  - `Network { Mainnet, Testnet }` mit `info_url()`, `exchange_url()`, `ws_url()`, `is_mainnet()`
  - `HyperliquidApi::new(network)`, `async fn info(&self, body: serde_json::Value) -> Result<serde_json::Value, ApiError>`, `async fn exchange(&self, request: &ExchangeRequest<'_>) -> Result<serde_json::Value, ApiError>`
  - `ApiError` mit bereits von Adressen befreiten Texten
  - `MarketInfo { coin, asset, sz_decimals, max_leverage }`, `ExchangePosition { coin, szi, entry_px, cross, leverage, liquidation_px, margin_used, position_value, unrealized_pnl }`, `AccountState { positions, account_value, total_margin_used, withdrawable, fetched_at_ms }`
  - `parse_meta(&Value) -> Result<Vec<MarketInfo>, String>`, `parse_clearinghouse(&Value, now_ms) -> Result<AccountState, String>`, `parse_mids(&Value) -> Result<HashMap<String, f64>, String>`
  - Abfragen: `meta`, `clearinghouse_state(user)`, `sub_accounts(user)`, `all_mids`, `user_fills_by_time(user, start_ms)`
  - `SharedState` mit `markets`, `mids`, `sources`, `account` (je `RwLock`), `source_position(address, coin) -> Option<ExchangePosition>`, `source_leverage(address, coin) -> Option<u32>`

- [ ] **Step 1: Tests schreiben** für `parse_meta` (BTC Index 0, `szDecimals` 5, `maxLeverage` 40), `parse_clearinghouse` (Position mit `szi "-0.5"`, Hebel `{"type":"isolated","value":10}`, `liquidationPx: null`), `parse_mids` (nur Märkte ohne `@` und ohne `:`), `ApiError`-Bereinigung (`"User or API Wallet 0xabc… does not exist."` → Adresse ersetzt).
- [ ] **Step 2: Rot sehen** (`cargo nextest run -E 'test(/perps::info/)'`).
- [ ] **Step 3: Implementieren**, dann grün, dann `cargo build --lib`.

### Task 4: Spiegelregeln

**Files:**
- Create: `src/perps/mirror.rs`
- Modify: `src/perps/mod.rs`
- Test: Unit-Tests in `mirror.rs`

**Interfaces:**
- Consumes: `types`, `wire`, `info::MarketInfo`, `info::ExchangePosition`
- Produces:
  - `Limits { max_leverage: u32, total_margin_usdc: f64, max_signal_age_ms: i64, min_order_notional_usdc: f64 }`
  - `MirrorInput<'a> { task: &'a PerpsTask, signal: &'a SourceSignal, source_leverage: Option<u32>, market: Option<&'a MarketInfo>, mid: Option<f64>, our_position: Option<&'a PerpsPosition>, our_leverage: Option<(bool, u32)>, free_margin: Option<f64>, total_margin_used: f64, limits: &'a Limits, now_ms: i64 }`
  - `Step::SetLeverage { coin, asset, leverage }`, `Step::Open { coin, asset, side, size, price, leverage }`, `Step::Close { coin, asset, side, size, price }`
  - `SkipReason` (`as_str()` für das Protokoll): `NotWatched`, `NoSourceState`, `NoMarket`, `NoMid`, `SignalStale`, `AlreadyOpen`, `SourceTooSmall`, `InsufficientCollateral`, `MarginCap`, `BelowMinNotional`, `NoPosition`, `SideMismatch`, `IncreasesNotCopied`, `BelowMinClose`
  - `pub fn decide(input: &MirrorInput<'_>) -> Result<Vec<Step>, SkipReason>`

- [ ] **Step 1: Tests schreiben** (Tabelle in `mirror.rs`): Eröffnen 10x, Margin 50, Mittelkurs 60000, BTC → `SetLeverage(10)` + `Open` mit Größe `0.00833` und Preis `60000 · 1,003` gerundet; Quelle 50x → 20x; ETH-Quelle 25x → 20x; SOL-Quelle 20x → 20x; Gesamtlimit 300, belegt 280, Margin 50 → `MarginCap`; freie Margin 30 → `InsufficientCollateral`; Signal 5 s alt → `SignalStale` beim Eröffnen, beim Schließen nicht; Markt nicht in der Whitelist → `NotWatched`; Quelle 50 USDC bei Mindestgröße 100 → `SourceTooSmall`; Margin 5 bei 1x → `BelowMinNotional`; `Increase` → `IncreasesNotCopied`; Quelle schließt 50 % → `Close` über die Hälfte unserer Größe; Rest unter 10 USDC → `BelowMinClose`; `Close` → volle Größe; `Close` ohne Position → `NoPosition`; Gegenrichtung → `SideMismatch`; `Flip` mit Long-Position → `Close` + `SetLeverage` + `Open` der Gegenrichtung; `Flip` ohne Position → wie Eröffnen; vorhandene Position im selben Markt → `AlreadyOpen`.
- [ ] **Step 2: Rot sehen** (`cargo nextest run -E 'test(/perps::mirror/)'`).
- [ ] **Step 3: Implementieren**, dann grün, dann `cargo build --lib`.

### Task 5: Buch (SQLite)

**Files:**
- Create: `src/perps/book.rs`
- Modify: `src/database/catalog.rs` (`PERPS`), `src/paths/database.rs` (`perps_db_path`), `src/database/configure.rs` (`PERPS_DB`), `src/perps/mod.rs`
- Test: Unit-Tests in `book.rs` mit einer Datei im temporären Verzeichnis

**Interfaces:**
- Consumes: `database::open::pool_at`, `database::catalog::StoreSpec`, `types`
- Produces: `PerpsBook` mit
  - `open(path: &Path) -> Result<Self, crate::errors::DatabaseError>`
  - Aufgaben: `list_tasks`, `get_task`, `insert_task(NewTask)`, `update_task(PerpsTask)`, `delete_task`
  - Positionen: `open_positions(mode: Option<TradingMode>)`, `position_for_coin(coin, mode)`, `insert_position`, `update_position`
  - Fills: `record_fill(OurFill)`
  - Signale: `claim_signal(NewSignal) -> Option<i64>` (None bei Duplikat), `finish_signal(id, outcome, detail)`
  - API-Wallet: `store_agent(ciphertext, nonce, address)`, `load_agent() -> Option<StoredAgent>`
  - Tabellen: `perps_tasks`, `perps_positions`, `perps_fills`, `perps_signals` (eindeutig auf `(address, tid)`), `perps_credentials`

- [ ] **Step 1: Tests schreiben:** Aufgabe anlegen, lesen, ändern, löschen; Position anlegen, nach Markt suchen, schließen; `claim_signal` gibt beim zweiten Mal `None`; API-Wallet speichern und laden; Schema-Version nach dem Öffnen.
- [ ] **Step 2: Rot sehen** (`cargo nextest run -E 'test(/perps::book/)'`).
- [ ] **Step 3: Implementieren** nach dem Muster von `src/trader/copy/database.rs` (Schema als `StoreSchema`, `ddl::run_batch`, asynchrone Hülle um `spawn_blocking`).
- [ ] **Step 4: Grün sehen**, dann `cargo build --lib`.

### Task 6: Fill-Stream (WebSocket)

**Files:**
- Create: `src/perps/stream.rs`
- Modify: `src/perps/mod.rs`
- Test: Unit-Tests in `stream.rs` mit lokalem Testserver (`tokio_tungstenite::accept_async` auf `127.0.0.1:0`)

**Interfaces:**
- Consumes: `types::SourceFill`
- Produces:
  - `StreamEvent { Fill(SourceFill), Snapshot { address: String, fills: Vec<SourceFill> }, Mids(HashMap<String, f64>), Connected, Disconnected(String) }`
  - `StreamConfig { url: String, ping_interval: Duration, read_timeout: Duration, reconnect_min: Duration, reconnect_max: Duration }`
  - `pub async fn run(config: StreamConfig, users: tokio::sync::watch::Receiver<Vec<String>>, tx: tokio::sync::mpsc::Sender<StreamEvent>, shutdown: Arc<Notify>)`
  - Deduplizierung über `tid` je Adresse (begrenzter Speicher), Snapshot-Fills nach Zeit sortiert

- [ ] **Step 1: Tests schreiben:** Snapshot wird als `Snapshot` gemeldet, sortiert; neue Fills als `Fill`, doppelte `tid` nur einmal; nach Wiederverbindung werden bekannte Fills nicht wiederholt, unbekannte nachgeholt; `allMids` → `Mids`; Server schließt → `Disconnected` und danach Wiederverbindung; ohne Pong nach Timeout → Wiederverbindung; geänderte Abonnentenliste → neue Verbindung mit der neuen Liste.
- [ ] **Step 2: Rot sehen** (`cargo nextest run -E 'test(/perps::stream/)'`).
- [ ] **Step 3: Implementieren** mit `tokio::select!` über Lesen, Ping-Timer, Timeout, Abonnentenänderung und Shutdown; exponentielles Warten bis `reconnect_max`.
- [ ] **Step 4: Grün sehen**, dann `cargo build --lib`.

### Task 7: Ausführung (Live und Paper)

**Files:**
- Create: `src/perps/executor.rs`, `src/perps/paper.rs`
- Modify: `src/perps/mod.rs`
- Test: Unit-Tests mit einem gefälschten `Exchange`

**Interfaces:**
- Consumes: `mirror::Step`, `actions`, `signer::AgentSigner`, `api::HyperliquidApi`, `book::PerpsBook`, `wire`
- Produces:
  - `OrderRequest { asset: u32, coin: String, side: OrderSide, size: f64, price: f64, reduce_only: bool, cloid: String }`
  - `#[async_trait] pub trait Exchange: Send + Sync { async fn set_leverage(&self, asset: u32, leverage: u32) -> Result<(), String>; async fn place_order(&self, order: &OrderRequest) -> Result<OrderOutcome, String>; }`
  - `LiveExecutor::new(api, signer, vault: Option<[u8; 20]>)` als `Exchange`; Nonce streng steigend
  - `pub struct ExecutionReport { steps_done: usize, opened: Option<(f64, f64)>, closed: Option<(f64, f64)>, pending_close: bool, error: Option<String> }`
  - `pub async fn run_steps(exchange: &dyn Exchange, book: &PerpsBook, task: &PerpsTask, signal: &SourceSignal, steps: &[Step], retry_delay: Duration) -> ExecutionReport`
  - `pub async fn run_paper(book, task, signal, steps, now_ms) -> ExecutionReport`

- [ ] **Step 1: Tests schreiben** (`executor`): Eröffnen füllt vollständig → Position im Buch mit tatsächlicher Größe und Durchschnittspreis, Fill gespeichert; Order ruht oder wird abgelehnt → keine Position; Hebel wird nur gesetzt, wenn er abweicht; Schließen füllt halb → Rest wird nachgeordert, Position danach geschlossen; Schließen füllt nie → `pending_close`, Position bleibt offen; Fehler beim Hebel → kein Orderversuch.
- [ ] **Step 2: Rot sehen** (`cargo nextest run -E 'test(/perps::executor/)'`).
- [ ] **Step 3: Implementieren**, dann grün.
- [ ] **Step 4: Tests schreiben** (`paper`): Eröffnen zum Mittelkurs mit Gebühr 0,045 %; Schließen rechnet Gewinn/Verlust; keine Aufrufe an die Börse.
- [ ] **Step 5: Rot sehen, implementieren, grün sehen**, dann `cargo build --lib`.

### Task 8: Abgleich, Wächter, Latenz

**Files:**
- Create: `src/perps/reconcile.rs`, `src/perps/limits.rs`, `src/perps/telemetry.rs`
- Modify: `src/perps/mod.rs`
- Test: Unit-Tests mit gefälschtem `Exchange` und Buch im temporären Verzeichnis

**Interfaces:**
- Consumes: `book`, `info::AccountState`, `state::SharedState`, `executor::Exchange`, `mirror::Limits`
- Produces:
  - `Guards { record_stream_message(now_ms)`, `record_exchange_error(now_ms)`, `record_exchange_ok()`, `can_open(now_ms, limits) -> Result<(), SkipReason> }`
  - `Telemetry { record(ms)`, `summary() -> LatencySummary { count, p50_ms, p95_ms, last_ms } }`
  - `pub async fn reconcile_positions(book: &PerpsBook, account: &AccountState, now_ms) -> Result<Vec<String>, String>` (Meldungen)
  - `pub async fn close_orphans(book, state: &SharedState, mid: impl Fn(&str) -> Option<f64>, close: impl Fn(&PerpsPosition, f64) -> Future<…>) -> Result<usize, String>`

- [ ] **Step 1: Tests schreiben** (`limits`): Stream ohne Nachricht 31 s → `can_open` lehnt ab; drei Börsenfehler → 60 s Pause; nach Erfolg wieder frei. (`telemetry`): p50/p95 aus 100 Werten.
- [ ] **Step 2: Rot sehen, implementieren, grün.**
- [ ] **Step 3: Tests schreiben** (`reconcile`): Position im Buch, auf der Börse nicht vorhanden → `closed` mit Grund `external`; Größe weicht ab → Buch folgt der Börse; fremde Position auf der Börse bleibt unberührt; Position, deren Quelle den Markt nicht mehr hält → Schließauftrag; Quelle hält den Markt → kein Auftrag; Quell-Zustand fehlt → kein Auftrag.
- [ ] **Step 4: Rot sehen, implementieren, grün**, dann `cargo build --lib`.

### Task 9: Dienst und Konfiguration

**Files:**
- Create: `src/perps/service.rs`, `src/config/schemas/perps.rs`
- Modify: `src/config/schemas/mod.rs`, `locales/en/config.ftl`, `src/run/services.rs`, `src/logger/tags.rs`, `src/perps/mod.rs`
- Test: Unit-Tests in `service.rs` (Verdrahtung mit gefälschtem `Exchange` und lokalem Testserver)

**Interfaces:**
- Consumes: alle bisherigen Teile
- Produces:
  - `PerpsConfig { enabled: bool = false, network: String = "mainnet", account_address: String = "", vault_address: String = "", max_leverage: u32 = 20, total_margin_usdc: f64 = 300.0, max_signal_age_ms: i64 = 2000 }`
  - `PerpsService` als `Service` (`is_enabled` nur bei `[perps] enabled` und abgeschlossener Initialisierung)
  - `pub async fn process_fill(ctx: &Engine, fill: SourceFill) -> Result<Option<String>, String>` — der Weg eines Fills

- [ ] **Step 1: Tests schreiben:** `process_fill` eröffnet im Modus `paper` eine Position und schreibt ein Signal; derselbe Fill ein zweites Mal tut nichts; im Modus `live` ohne API-Wallet wird nicht gehandelt; deaktivierte Aufgabe wird ignoriert.
- [ ] **Step 2: Rot sehen** (`cargo nextest run -E 'test(/perps::service/)'`).
- [ ] **Step 3: Implementieren.** Aufbau: Buch öffnen → Märkte laden → Quell-Zustände und Kontozustand laden → Stream, Poller (3 s), Abgleich (10 s) starten → Ereignisse verarbeiten. Ohne aktivierte Aufgaben wartet der Dienst. Konfigurationskatalog-Test (`config_catalog_covers_fields`) muss grün bleiben.
- [ ] **Step 4: Grün sehen**, dann `cargo build --lib` und `cargo nextest run -E 'test(/config::metadata_catalog/)'`.

### Task 10: API und Seite

**Files:**
- Create: `src/webserver/routes/perps.rs`, `src/perps/control.rs`, Seite `/perps` (Vorlage und Skript nach Muster von `/copy`)
- Modify: `src/webserver/routes/mod.rs`
- Test: Unit-Tests in `control.rs`; Routen-Test über den bestehenden Router-Testaufbau

**Interfaces:**
- Consumes: `book`, `control`, `state`, `telemetry`, `secure_storage`
- Produces:
  - `GET /api/perps/status`, `GET /api/perps/tasks`, `POST /api/perps/tasks`, `PATCH /api/perps/tasks/{id}`, `DELETE /api/perps/tasks/{id}`, `POST /api/perps/tasks/{id}/mode`, `GET /api/perps/positions`, `GET /api/perps/fills`, `GET /api/perps/signals`, `POST /api/perps/positions/{id}/close`, `POST /api/perps/credentials`, `DELETE /api/perps/credentials`
  - `control::validate_new_task`, `control::validate_update`, `control::mode_change_allowed`

- [ ] **Step 1: Tests schreiben** (`control`): Adresse muss `0x` + 40 Hex-Zeichen sein; Märkte nicht leer und ohne `:` oder `@`; Margin > 0; Hebel 1–20; Moduswechsel `paper → live` nur mit ausdrücklicher Bestätigung; kein Wechsel bei pausierter Aufgabe.
- [ ] **Step 2: Rot sehen, implementieren, grün.**
- [ ] **Step 3: Routen implementieren** und in `api_routes()` einhängen; der Schlüssel des API-Wallets wird verschlüsselt gespeichert und nie zurückgegeben.
- [ ] **Step 4: Seite `/perps`** mit Aufgabenliste, offenen Positionen, letzten Fills und Latenz; Sichtprüfung im Browser.
- [ ] **Step 5:** `cargo build --lib`, danach `cargo nextest run -E 'test(/perps/)'`.

### Task 11: Testnet-Durchlauf und Abschluss

**Files:**
- Create: `tests/perps_testnet.rs` (nur auf Anforderung, `#[ignore]`), `docs/perps-setup.md`
- Test: Ende-zu-Ende auf `https://api.hyperliquid-testnet.xyz` mit einem Wegwerf-Konto

**Interfaces:**
- Consumes: alles
- Produces: `docs/perps-setup.md` (API-Wallet einrichten, Kontoadresse eintragen, Aufgaben anlegen, Modus wechseln)

- [ ] **Step 1: Wegwerf-Konto erzeugen**, Testnet-Guthaben anfordern, API-Wallet freigeben (nur Testnet).
- [ ] **Step 2: Durchlauf:** `clearinghouseState` lesen, Hebel setzen, kleine Order eröffnen und schließen, `userFills` prüfen. Ergebnisse im Abschlussbericht nennen.
- [ ] **Step 3: Gesamtlauf:** `cargo nextest run` — Zahl der bekannten Fehlschläge darf nicht über 23 steigen; `cargo nextest run -E 'test(/helius/)'` bleibt grün.
- [ ] **Step 4: Abschlussbericht** auf Deutsch: Was gebaut wurde, was geprüft ist, was offen ist (Quell-Wallets, API-Wallet des Nutzers, Freigabe für Live).

---

## Selbstprüfung des Plans

- **Abdeckung des Entwurfs:** Architektur (Tasks 1–10), Spiegelregeln (1, 4), Ausführung (2, 7), Grenzen und Ausfälle (8, 9), Betrieb (9, 10, 11), Tests (in jeder Aufgabe).
- **Platzhalter:** keine; jede Aufgabe nennt Dateien, Signaturen und konkrete Testfälle.
- **Typkonsistenz:** `Step`, `SkipReason`, `OrderOutcome`, `Exchange`, `PerpsBook`, `SharedState` und `SourceSignal` werden in der Aufgabe definiert, in der sie zuerst gebraucht werden, und danach unverändert verwendet.
