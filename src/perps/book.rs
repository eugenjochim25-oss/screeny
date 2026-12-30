// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! The perps book: the tasks, the positions Screeny opened, its own fills, the claim on
//! every source fill it acted on and the sealed API wallet, in the store `perps.db`.

use std::fmt;
use std::path::Path;

use r2d2::{Pool, PooledConnection};
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::chains::ChainScope;
use crate::database::schema::{ddl, SchemaContext, StoreSchema};
use crate::errors::DatabaseError;
use crate::trader::paper::TradingMode;

use super::now_ms;
use super::types::{OrderSide, PerpsPosition, PerpsTask, PositionSide, PositionStatus, SignalKind};

/// A task as it is handed to the book: everything but the id and the timestamps the
/// book assigns.
#[derive(Debug, Clone, PartialEq)]
pub struct NewTask {
    pub name: String,
    /// The watched wallet, lower-cased.
    pub address: String,
    /// The markets that are copied, in the exchange's spelling.
    pub coins: Vec<String>,
    pub enabled: bool,
    pub mode: TradingMode,
    pub margin_per_trade_usdc: f64,
    pub max_leverage: u32,
    pub min_source_notional_usdc: f64,
    pub slippage_pct: f64,
    pub close_slippage_pct: f64,
}

/// One fill of the user's own account that a task produced.
#[derive(Debug, Clone, PartialEq)]
pub struct OurFill {
    /// The row id; zero until the book has recorded the fill.
    pub id: i64,
    pub task_id: i64,
    pub position_id: i64,
    pub coin: String,
    pub side: OrderSide,
    pub size: f64,
    pub price: f64,
    pub fee_usdc: f64,
    /// The price gain or loss this fill realised, before fees; zero while opening.
    pub realized_pnl_usdc: f64,
    pub reduce_only: bool,
    /// The client order id the order was sent with.
    pub cloid: String,
    /// The exchange's order id, once a fill was reported.
    pub oid: Option<u64>,
    pub mode: TradingMode,
    pub at_ms: i64,
}

/// A source fill a task is about to act on, before the book has accepted it.
#[derive(Debug, Clone, PartialEq)]
pub struct NewSignal {
    pub task_id: i64,
    /// The watched wallet, lower-cased.
    pub address: String,
    /// The exchange's trade id: a wallet's fill is claimed once.
    pub tid: u64,
    pub coin: String,
    pub kind: SignalKind,
    pub px: f64,
    pub sz: f64,
    pub time_ms: i64,
}

/// A claimed source fill and what became of it.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredSignal {
    pub id: i64,
    pub task_id: i64,
    pub address: String,
    pub tid: u64,
    pub coin: String,
    pub kind: SignalKind,
    pub px: f64,
    pub sz: f64,
    pub time_ms: i64,
    pub claimed_at_ms: i64,
    /// `None` until the task finished acting on the fill.
    pub outcome: Option<String>,
    pub detail: Option<String>,
}

/// The API wallet: the address that signs and the sealed key.
#[derive(Clone, PartialEq)]
pub struct StoredAgent {
    pub address: String,
    pub ciphertext: String,
    pub nonce: String,
    pub stored_at_ms: i64,
}

impl fmt::Debug for StoredAgent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StoredAgent")
            .field("address", &"<redacted>")
            .field("key", &"<sealed>")
            .field("stored_at_ms", &self.stored_at_ms)
            .finish()
    }
}

/// The schema of `perps.db`.
pub(crate) const SCHEMA: StoreSchema = StoreSchema {
    version: 1,
    min_reader_version: 1,
    baseline: 1,
    renames: None,
    step,
    legacy_stamp: None,
};

/// Creates the tables. Runs inside the opener's transaction, so a step refused here
/// leaves the store exactly as it was.
fn step(
    transaction: &rusqlite::Transaction<'_>,
    _: &SchemaContext,
) -> Result<(), DatabaseError> {
    ddl::run_batch(transaction, "create perps tables", SCHEMA_SQL)
}

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS perps_tasks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    address TEXT NOT NULL,
    coins_json TEXT NOT NULL,
    enabled INTEGER NOT NULL,
    mode TEXT NOT NULL,
    margin_per_trade_usdc REAL NOT NULL,
    max_leverage INTEGER NOT NULL,
    min_source_notional_usdc REAL NOT NULL,
    slippage_pct REAL NOT NULL,
    close_slippage_pct REAL NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS perps_positions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id INTEGER NOT NULL,
    coin TEXT NOT NULL,
    side TEXT NOT NULL,
    size REAL NOT NULL,
    entry_px REAL NOT NULL,
    leverage INTEGER NOT NULL,
    margin_usdc REAL NOT NULL,
    mode TEXT NOT NULL,
    status TEXT NOT NULL,
    close_reason TEXT,
    opened_at_ms INTEGER NOT NULL,
    closed_at_ms INTEGER,
    source_tid INTEGER NOT NULL
);
-- One position per market and mode: a second open or closing row for a market that
-- already has one is refused, so two fills can never book the same position twice.
CREATE UNIQUE INDEX IF NOT EXISTS idx_perps_positions_open
    ON perps_positions(mode, coin) WHERE status IN ('open', 'closing');
CREATE TABLE IF NOT EXISTS perps_fills (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id INTEGER NOT NULL,
    position_id INTEGER NOT NULL,
    coin TEXT NOT NULL,
    side TEXT NOT NULL,
    size REAL NOT NULL,
    price REAL NOT NULL,
    fee_usdc REAL NOT NULL,
    realized_pnl_usdc REAL NOT NULL,
    reduce_only INTEGER NOT NULL,
    cloid TEXT NOT NULL,
    oid INTEGER,
    mode TEXT NOT NULL,
    at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_perps_fills_position ON perps_fills(position_id);
CREATE TABLE IF NOT EXISTS perps_signals (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id INTEGER NOT NULL,
    address TEXT NOT NULL,
    tid INTEGER NOT NULL,
    coin TEXT NOT NULL,
    kind TEXT NOT NULL,
    px REAL NOT NULL,
    sz REAL NOT NULL,
    time_ms INTEGER NOT NULL,
    claimed_at_ms INTEGER NOT NULL,
    outcome TEXT,
    detail TEXT,
    UNIQUE (address, tid)
);
CREATE TABLE IF NOT EXISTS perps_credentials (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    address TEXT NOT NULL,
    ciphertext TEXT NOT NULL,
    nonce TEXT NOT NULL,
    stored_at_ms INTEGER NOT NULL
);
"#;

const TASK_COLUMNS: &str = "id, name, address, coins_json, enabled, mode, margin_per_trade_usdc, \
     max_leverage, min_source_notional_usdc, slippage_pct, close_slippage_pct, created_at_ms, updated_at_ms";
const POSITION_COLUMNS: &str = "id, task_id, coin, side, size, entry_px, leverage, margin_usdc, mode, \
     status, close_reason, opened_at_ms, closed_at_ms, source_tid";
const FILL_COLUMNS: &str = "id, task_id, position_id, coin, side, size, price, fee_usdc, \
     realized_pnl_usdc, reduce_only, cloid, oid, mode, at_ms";
const SIGNAL_COLUMNS: &str = "id, task_id, address, tid, coin, kind, px, sz, time_ms, claimed_at_ms, \
     outcome, detail";

/// Decodes a stored keyword; a value this build does not know refuses the read.
fn stored<T>(what: &str, id: &str, parse: impl Fn(&str) -> Option<T>) -> rusqlite::Result<T> {
    parse(id).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            format!("unknown {what} {id:?}").into(),
        )
    })
}

/// Reads an unsigned column that SQLite keeps as a signed integer.
fn unsigned<T: TryFrom<i64>>(what: &str, value: i64) -> rusqlite::Result<T> {
    T::try_from(value).map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            format!("{what} {value} is out of range").into(),
        )
    })
}

/// An exchange id that does not fit the book's signed column.
fn stored_id(what: &str, value: u64) -> Result<i64, DatabaseError> {
    i64::try_from(value).map_err(|_| DatabaseError::Query {
        operation: format!("store a {what}"),
        message: format!("{value} does not fit the book's column"),
    })
}

fn encode_coins(coins: &[String]) -> Result<String, DatabaseError> {
    serde_json::to_string(coins).map_err(|error| DatabaseError::Query {
        operation: "encode the markets of a perps task".to_owned(),
        message: error.to_string(),
    })
}

fn task_from_row(row: &Row<'_>) -> rusqlite::Result<PerpsTask> {
    let coins_json: String = row.get(3)?;
    Ok(PerpsTask {
        id: row.get(0)?,
        name: row.get(1)?,
        address: row.get(2)?,
        coins: serde_json::from_str(&coins_json).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Text,
                format!("unreadable markets {coins_json:?}: {error}").into(),
            )
        })?,
        enabled: row.get::<_, bool>(4)?,
        mode: stored("mode", &row.get::<_, String>(5)?, TradingMode::parse)?,
        margin_per_trade_usdc: row.get(6)?,
        max_leverage: unsigned("leverage", row.get(7)?)?,
        min_source_notional_usdc: row.get(8)?,
        slippage_pct: row.get(9)?,
        close_slippage_pct: row.get(10)?,
        created_at_ms: row.get(11)?,
        updated_at_ms: row.get(12)?,
    })
}

fn position_from_row(row: &Row<'_>) -> rusqlite::Result<PerpsPosition> {
    Ok(PerpsPosition {
        id: row.get(0)?,
        task_id: row.get(1)?,
        coin: row.get(2)?,
        side: stored("side", &row.get::<_, String>(3)?, PositionSide::parse)?,
        size: row.get(4)?,
        entry_px: row.get(5)?,
        leverage: unsigned("leverage", row.get(6)?)?,
        margin_usdc: row.get(7)?,
        mode: stored("mode", &row.get::<_, String>(8)?, TradingMode::parse)?,
        status: stored("status", &row.get::<_, String>(9)?, PositionStatus::parse)?,
        close_reason: row.get(10)?,
        opened_at_ms: row.get(11)?,
        closed_at_ms: row.get(12)?,
        source_tid: unsigned("source fill id", row.get(13)?)?,
    })
}

fn fill_from_row(row: &Row<'_>) -> rusqlite::Result<OurFill> {
    Ok(OurFill {
        id: row.get(0)?,
        task_id: row.get(1)?,
        position_id: row.get(2)?,
        coin: row.get(3)?,
        side: stored("side", &row.get::<_, String>(4)?, OrderSide::parse)?,
        size: row.get(5)?,
        price: row.get(6)?,
        fee_usdc: row.get(7)?,
        realized_pnl_usdc: row.get(8)?,
        reduce_only: row.get::<_, bool>(9)?,
        cloid: row.get(10)?,
        oid: row
            .get::<_, Option<i64>>(11)?
            .map(|oid| unsigned("order id", oid))
            .transpose()?,
        mode: stored("mode", &row.get::<_, String>(12)?, TradingMode::parse)?,
        at_ms: row.get(13)?,
    })
}

fn signal_from_row(row: &Row<'_>) -> rusqlite::Result<StoredSignal> {
    Ok(StoredSignal {
        id: row.get(0)?,
        task_id: row.get(1)?,
        address: row.get(2)?,
        tid: unsigned("source fill id", row.get(3)?)?,
        coin: row.get(4)?,
        kind: stored("signal kind", &row.get::<_, String>(5)?, SignalKind::parse)?,
        px: row.get(6)?,
        sz: row.get(7)?,
        time_ms: row.get(8)?,
        claimed_at_ms: row.get(9)?,
        outcome: row.get(10)?,
        detail: row.get(11)?,
    })
}

/// Binds every column of a read to `table`, for a read that joins other tables.
fn qualified(table: &str, columns: &str) -> String {
    columns
        .split(", ")
        .map(|column| format!("{table}.{column}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn query_all<T>(
    connection: &Connection,
    sql: &str,
    parameters: &[&dyn rusqlite::ToSql],
    map: fn(&Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>, DatabaseError> {
    let mut statement = connection.prepare(sql).map_err(DatabaseError::from)?;
    let rows = statement
        .query_map(parameters, map)
        .map_err(DatabaseError::from)?
        .collect::<rusqlite::Result<Vec<T>>>()
        .map_err(DatabaseError::from)?;
    Ok(rows)
}

/// Runs one book operation off the runtime's worker threads.
async fn blocking<T, F>(work: F) -> Result<T, DatabaseError>
where
    F: FnOnce() -> Result<T, DatabaseError> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| DatabaseError::Query {
            operation: "run a perps book operation".to_owned(),
            message: error.to_string(),
        })?
}

/// The book of the perps module.
#[derive(Clone)]
pub struct PerpsBook {
    pool: Pool<SqliteConnectionManager>,
}

impl PerpsBook {
    /// Opens the book on the store file at `path`: the store's own file, or an
    /// isolated copy for tests and offline tools.
    pub fn open(path: &Path) -> Result<Self, DatabaseError> {
        let pool = crate::database::open::pool_at(
            &crate::database::catalog::PERPS,
            path,
            ChainScope::All.chains(),
        )?;
        Ok(Self { pool })
    }

    fn connection(&self) -> Result<PooledConnection<SqliteConnectionManager>, DatabaseError> {
        self.pool.get().map_err(DatabaseError::from)
    }

    /// Every task, in the order they were created.
    pub async fn list_tasks(&self) -> Result<Vec<PerpsTask>, DatabaseError> {
        let book = self.clone();
        blocking(move || book.list_tasks_sync()).await
    }

    fn list_tasks_sync(&self) -> Result<Vec<PerpsTask>, DatabaseError> {
        let connection = self.connection()?;
        query_all(
            &connection,
            &format!("SELECT {TASK_COLUMNS} FROM perps_tasks ORDER BY id ASC"),
            &[],
            task_from_row,
        )
    }

    pub async fn get_task(&self, id: i64) -> Result<Option<PerpsTask>, DatabaseError> {
        let book = self.clone();
        blocking(move || book.get_task_sync(id)).await
    }

    fn get_task_sync(&self, id: i64) -> Result<Option<PerpsTask>, DatabaseError> {
        let connection = self.connection()?;
        connection
            .query_row(
                &format!("SELECT {TASK_COLUMNS} FROM perps_tasks WHERE id = ?1"),
                params![id],
                task_from_row,
            )
            .optional()
            .map_err(DatabaseError::from)
    }

    /// Stores a new task and returns it with its id and timestamps.
    pub async fn insert_task(&self, task: NewTask) -> Result<PerpsTask, DatabaseError> {
        let book = self.clone();
        blocking(move || book.insert_task_sync(task)).await
    }

    fn insert_task_sync(&self, task: NewTask) -> Result<PerpsTask, DatabaseError> {
        let connection = self.connection()?;
        let coins_json = encode_coins(&task.coins)?;
        let now = now_ms();
        connection
            .execute(
                "INSERT INTO perps_tasks (name, address, coins_json, enabled, mode, \
                 margin_per_trade_usdc, max_leverage, min_source_notional_usdc, slippage_pct, \
                 close_slippage_pct, created_at_ms, updated_at_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11)",
                params![
                    task.name,
                    task.address,
                    coins_json,
                    task.enabled,
                    task.mode.as_str(),
                    task.margin_per_trade_usdc,
                    task.max_leverage,
                    task.min_source_notional_usdc,
                    task.slippage_pct,
                    task.close_slippage_pct,
                    now,
                ],
            )
            .map_err(DatabaseError::from)?;
        Ok(PerpsTask {
            id: connection.last_insert_rowid(),
            name: task.name,
            address: task.address,
            coins: task.coins,
            enabled: task.enabled,
            mode: task.mode,
            margin_per_trade_usdc: task.margin_per_trade_usdc,
            max_leverage: task.max_leverage,
            min_source_notional_usdc: task.min_source_notional_usdc,
            slippage_pct: task.slippage_pct,
            close_slippage_pct: task.close_slippage_pct,
            created_at_ms: now,
            updated_at_ms: now,
        })
    }

    /// Writes every setting of `task` and stamps its update time. Whether a task
    /// with that id existed.
    pub async fn update_task(&self, task: PerpsTask) -> Result<bool, DatabaseError> {
        let book = self.clone();
        blocking(move || book.update_task_sync(task)).await
    }

    fn update_task_sync(&self, task: PerpsTask) -> Result<bool, DatabaseError> {
        let connection = self.connection()?;
        let coins_json = encode_coins(&task.coins)?;
        let changed = connection
            .execute(
                "UPDATE perps_tasks SET name = ?1, address = ?2, coins_json = ?3, enabled = ?4, \
                 mode = ?5, margin_per_trade_usdc = ?6, max_leverage = ?7, \
                 min_source_notional_usdc = ?8, slippage_pct = ?9, close_slippage_pct = ?10, \
                 updated_at_ms = ?11 WHERE id = ?12",
                params![
                    task.name,
                    task.address,
                    coins_json,
                    task.enabled,
                    task.mode.as_str(),
                    task.margin_per_trade_usdc,
                    task.max_leverage,
                    task.min_source_notional_usdc,
                    task.slippage_pct,
                    task.close_slippage_pct,
                    now_ms(),
                    task.id,
                ],
            )
            .map_err(DatabaseError::from)?;
        Ok(changed > 0)
    }

    /// Whether a task with that id was deleted.
    pub async fn delete_task(&self, id: i64) -> Result<bool, DatabaseError> {
        let book = self.clone();
        blocking(move || book.delete_task_sync(id)).await
    }

    fn delete_task_sync(&self, id: i64) -> Result<bool, DatabaseError> {
        let connection = self.connection()?;
        let removed = connection
            .execute("DELETE FROM perps_tasks WHERE id = ?1", params![id])
            .map_err(DatabaseError::from)?;
        Ok(removed > 0)
    }

    /// The positions that are open or closing, in the order they were opened;
    /// `mode` narrows the list to one mode.
    pub async fn open_positions(
        &self,
        mode: Option<TradingMode>,
    ) -> Result<Vec<PerpsPosition>, DatabaseError> {
        let book = self.clone();
        blocking(move || book.open_positions_sync(mode)).await
    }

    fn open_positions_sync(
        &self,
        mode: Option<TradingMode>,
    ) -> Result<Vec<PerpsPosition>, DatabaseError> {
        let connection = self.connection()?;
        let from = format!("SELECT {POSITION_COLUMNS} FROM perps_positions");
        match mode {
            Some(mode) => query_all(
                &connection,
                &format!(
                    "{from} WHERE mode = ?1 AND status IN ('open', 'closing') ORDER BY id ASC"
                ),
                params![mode.as_str()],
                position_from_row,
            ),
            None => query_all(
                &connection,
                &format!("{from} WHERE status IN ('open', 'closing') ORDER BY id ASC"),
                &[],
                position_from_row,
            ),
        }
    }

    /// The open or closing position of `coin` in `mode`.
    pub async fn position_for_coin(
        &self,
        coin: &str,
        mode: TradingMode,
    ) -> Result<Option<PerpsPosition>, DatabaseError> {
        let book = self.clone();
        let coin = coin.to_owned();
        blocking(move || book.position_for_coin_sync(&coin, mode)).await
    }

    fn position_for_coin_sync(
        &self,
        coin: &str,
        mode: TradingMode,
    ) -> Result<Option<PerpsPosition>, DatabaseError> {
        let connection = self.connection()?;
        connection
            .query_row(
                &format!(
                    "SELECT {POSITION_COLUMNS} FROM perps_positions \
                     WHERE mode = ?1 AND coin = ?2 AND status IN ('open', 'closing')"
                ),
                params![mode.as_str(), coin],
                position_from_row,
            )
            .optional()
            .map_err(DatabaseError::from)
    }

    /// The position with that id, whatever its status.
    pub async fn get_position(&self, id: i64) -> Result<Option<PerpsPosition>, DatabaseError> {
        let book = self.clone();
        blocking(move || book.get_position_sync(id)).await
    }

    fn get_position_sync(&self, id: i64) -> Result<Option<PerpsPosition>, DatabaseError> {
        let connection = self.connection()?;
        connection
            .query_row(
                &format!("SELECT {POSITION_COLUMNS} FROM perps_positions WHERE id = ?1"),
                params![id],
                position_from_row,
            )
            .optional()
            .map_err(DatabaseError::from)
    }

    /// The positions of every status, newest first.
    pub async fn positions(
        &self,
        mode: Option<TradingMode>,
        limit: u32,
    ) -> Result<Vec<PerpsPosition>, DatabaseError> {
        let book = self.clone();
        blocking(move || book.positions_sync(mode, limit)).await
    }

    fn positions_sync(
        &self,
        mode: Option<TradingMode>,
        limit: u32,
    ) -> Result<Vec<PerpsPosition>, DatabaseError> {
        let connection = self.connection()?;
        let from = format!("SELECT {POSITION_COLUMNS} FROM perps_positions");
        let limit = i64::from(limit);
        match mode {
            Some(mode) => query_all(
                &connection,
                &format!("{from} WHERE mode = ?1 ORDER BY id DESC LIMIT ?2"),
                params![mode.as_str(), limit],
                position_from_row,
            ),
            None => query_all(
                &connection,
                &format!("{from} ORDER BY id DESC LIMIT ?1"),
                params![limit],
                position_from_row,
            ),
        }
    }

    /// Stores a position and returns it with its id.
    pub async fn insert_position(
        &self,
        position: PerpsPosition,
    ) -> Result<PerpsPosition, DatabaseError> {
        let book = self.clone();
        blocking(move || book.insert_position_sync(position)).await
    }

    fn insert_position_sync(
        &self,
        position: PerpsPosition,
    ) -> Result<PerpsPosition, DatabaseError> {
        let connection = self.connection()?;
        let source_tid = stored_id("source fill id", position.source_tid)?;
        connection
            .execute(
                "INSERT INTO perps_positions (task_id, coin, side, size, entry_px, leverage, \
                 margin_usdc, mode, status, close_reason, opened_at_ms, closed_at_ms, source_tid) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    position.task_id,
                    position.coin,
                    position.side.as_str(),
                    position.size,
                    position.entry_px,
                    position.leverage,
                    position.margin_usdc,
                    position.mode.as_str(),
                    position.status.as_str(),
                    position.close_reason,
                    position.opened_at_ms,
                    position.closed_at_ms,
                    source_tid,
                ],
            )
            .map_err(DatabaseError::from)?;
        Ok(PerpsPosition {
            id: connection.last_insert_rowid(),
            ..position
        })
    }

    /// Writes every field of `position`. Whether a position with that id existed.
    pub async fn update_position(&self, position: PerpsPosition) -> Result<bool, DatabaseError> {
        let book = self.clone();
        blocking(move || book.update_position_sync(position)).await
    }

    fn update_position_sync(&self, position: PerpsPosition) -> Result<bool, DatabaseError> {
        let connection = self.connection()?;
        let source_tid = stored_id("source fill id", position.source_tid)?;
        let changed = connection
            .execute(
                "UPDATE perps_positions SET task_id = ?1, coin = ?2, side = ?3, size = ?4, \
                 entry_px = ?5, leverage = ?6, margin_usdc = ?7, mode = ?8, status = ?9, \
                 close_reason = ?10, opened_at_ms = ?11, closed_at_ms = ?12, source_tid = ?13 \
                 WHERE id = ?14",
                params![
                    position.task_id,
                    position.coin,
                    position.side.as_str(),
                    position.size,
                    position.entry_px,
                    position.leverage,
                    position.margin_usdc,
                    position.mode.as_str(),
                    position.status.as_str(),
                    position.close_reason,
                    position.opened_at_ms,
                    position.closed_at_ms,
                    source_tid,
                    position.id,
                ],
            )
            .map_err(DatabaseError::from)?;
        Ok(changed > 0)
    }

    /// Stores one fill of the user's own account and returns it with its id.
    pub async fn record_fill(&self, fill: OurFill) -> Result<OurFill, DatabaseError> {
        let book = self.clone();
        blocking(move || book.record_fill_sync(fill)).await
    }

    fn record_fill_sync(&self, fill: OurFill) -> Result<OurFill, DatabaseError> {
        let connection = self.connection()?;
        let oid = fill.oid.map(|oid| stored_id("order id", oid)).transpose()?;
        connection
            .execute(
                "INSERT INTO perps_fills (task_id, position_id, coin, side, size, price, fee_usdc, \
                 realized_pnl_usdc, reduce_only, cloid, oid, mode, at_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    fill.task_id,
                    fill.position_id,
                    fill.coin,
                    fill.side.as_str(),
                    fill.size,
                    fill.price,
                    fill.fee_usdc,
                    fill.realized_pnl_usdc,
                    fill.reduce_only,
                    fill.cloid,
                    oid,
                    fill.mode.as_str(),
                    fill.at_ms,
                ],
            )
            .map_err(DatabaseError::from)?;
        Ok(OurFill {
            id: connection.last_insert_rowid(),
            ..fill
        })
    }

    /// The recorded fills, newest first.
    pub async fn fills(&self, limit: u32) -> Result<Vec<OurFill>, DatabaseError> {
        let book = self.clone();
        blocking(move || book.fills_sync(limit)).await
    }

    fn fills_sync(&self, limit: u32) -> Result<Vec<OurFill>, DatabaseError> {
        let connection = self.connection()?;
        query_all(
            &connection,
            &format!("SELECT {FILL_COLUMNS} FROM perps_fills ORDER BY id DESC LIMIT ?1"),
            params![i64::from(limit)],
            fill_from_row,
        )
    }

    /// The recorded fills of one trading mode, newest first.
    pub async fn fills_in_mode(
        &self,
        mode: TradingMode,
        limit: u32,
    ) -> Result<Vec<OurFill>, DatabaseError> {
        let book = self.clone();
        blocking(move || book.fills_in_mode_sync(mode, limit)).await
    }

    fn fills_in_mode_sync(
        &self,
        mode: TradingMode,
        limit: u32,
    ) -> Result<Vec<OurFill>, DatabaseError> {
        let connection = self.connection()?;
        query_all(
            &connection,
            &format!(
                "SELECT {FILL_COLUMNS} FROM perps_fills WHERE mode = ?1 ORDER BY id DESC LIMIT ?2"
            ),
            params![mode.as_str(), i64::from(limit)],
            fill_from_row,
        )
    }

    /// Claims a source fill for a task: `Some(id)` the first time a wallet's fill
    /// is claimed, `None` for every later claim of the same fill.
    pub async fn claim_signal(&self, signal: NewSignal) -> Result<Option<i64>, DatabaseError> {
        let book = self.clone();
        blocking(move || book.claim_signal_sync(signal)).await
    }

    fn claim_signal_sync(&self, signal: NewSignal) -> Result<Option<i64>, DatabaseError> {
        let connection = self.connection()?;
        let tid = stored_id("source fill id", signal.tid)?;
        let claimed = connection
            .execute(
                "INSERT INTO perps_signals (task_id, address, tid, coin, kind, px, sz, time_ms, \
                 claimed_at_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) \
                 ON CONFLICT (address, tid) DO NOTHING",
                params![
                    signal.task_id,
                    signal.address,
                    tid,
                    signal.coin,
                    signal.kind.as_str(),
                    signal.px,
                    signal.sz,
                    signal.time_ms,
                    now_ms(),
                ],
            )
            .map_err(DatabaseError::from)?;
        Ok((claimed > 0).then(|| connection.last_insert_rowid()))
    }

    /// Records what became of a claimed fill. Whether a signal with that id existed.
    pub async fn finish_signal(
        &self,
        id: i64,
        outcome: &str,
        detail: Option<&str>,
    ) -> Result<bool, DatabaseError> {
        let book = self.clone();
        let outcome = outcome.to_owned();
        let detail = detail.map(str::to_owned);
        blocking(move || book.finish_signal_sync(id, &outcome, detail.as_deref())).await
    }

    fn finish_signal_sync(
        &self,
        id: i64,
        outcome: &str,
        detail: Option<&str>,
    ) -> Result<bool, DatabaseError> {
        let connection = self.connection()?;
        let changed = connection
            .execute(
                "UPDATE perps_signals SET outcome = ?2, detail = ?3 WHERE id = ?1",
                params![id, outcome, detail],
            )
            .map_err(DatabaseError::from)?;
        Ok(changed > 0)
    }

    /// The claimed source fills, newest first.
    pub async fn signals(&self, limit: u32) -> Result<Vec<StoredSignal>, DatabaseError> {
        let book = self.clone();
        blocking(move || book.signals_sync(limit)).await
    }

    fn signals_sync(&self, limit: u32) -> Result<Vec<StoredSignal>, DatabaseError> {
        let connection = self.connection()?;
        query_all(
            &connection,
            &format!("SELECT {SIGNAL_COLUMNS} FROM perps_signals ORDER BY id DESC LIMIT ?1"),
            params![i64::from(limit)],
            signal_from_row,
        )
    }

    /// The claimed source fills of the tasks of one trading mode, newest first.
    pub async fn signals_in_mode(
        &self,
        mode: TradingMode,
        limit: u32,
    ) -> Result<Vec<StoredSignal>, DatabaseError> {
        let book = self.clone();
        blocking(move || book.signals_in_mode_sync(mode, limit)).await
    }

    fn signals_in_mode_sync(
        &self,
        mode: TradingMode,
        limit: u32,
    ) -> Result<Vec<StoredSignal>, DatabaseError> {
        let connection = self.connection()?;
        query_all(
            &connection,
            &format!(
                "SELECT {} FROM perps_signals AS s JOIN perps_tasks AS t ON t.id = s.task_id \
                 WHERE t.mode = ?1 ORDER BY s.id DESC LIMIT ?2",
                qualified("s", SIGNAL_COLUMNS)
            ),
            params![mode.as_str(), i64::from(limit)],
            signal_from_row,
        )
    }

    /// The wallet a claimed fill of a task came from, if the fill was claimed for
    /// that task. A task may watch a wallet whose sub-accounts trade as well; this
    /// tells which of them a position has to be compared with.
    pub async fn signal_address(
        &self,
        task_id: i64,
        tid: u64,
    ) -> Result<Option<String>, DatabaseError> {
        let book = self.clone();
        blocking(move || book.signal_address_sync(task_id, tid)).await
    }

    fn signal_address_sync(
        &self,
        task_id: i64,
        tid: u64,
    ) -> Result<Option<String>, DatabaseError> {
        let connection = self.connection()?;
        let tid = stored_id("source fill id", tid)?;
        connection
            .query_row(
                "SELECT address FROM perps_signals WHERE task_id = ?1 AND tid = ?2 \
                 ORDER BY id ASC LIMIT 1",
                params![task_id, tid],
                |row| row.get(0),
            )
            .optional()
            .map_err(DatabaseError::from)
    }

    /// Stores the sealed API wallet, replacing the one held before.
    pub async fn store_agent(
        &self,
        ciphertext: &str,
        nonce: &str,
        address: &str,
    ) -> Result<(), DatabaseError> {
        let book = self.clone();
        let ciphertext = ciphertext.to_owned();
        let nonce = nonce.to_owned();
        let address = address.to_owned();
        blocking(move || book.store_agent_sync(&ciphertext, &nonce, &address)).await
    }

    fn store_agent_sync(
        &self,
        ciphertext: &str,
        nonce: &str,
        address: &str,
    ) -> Result<(), DatabaseError> {
        let connection = self.connection()?;
        connection
            .execute(
                "INSERT INTO perps_credentials (id, address, ciphertext, nonce, stored_at_ms) \
                 VALUES (1, ?1, ?2, ?3, ?4) \
                 ON CONFLICT (id) DO UPDATE SET address = excluded.address, \
                 ciphertext = excluded.ciphertext, nonce = excluded.nonce, \
                 stored_at_ms = excluded.stored_at_ms",
                params![address, ciphertext, nonce, now_ms()],
            )
            .map_err(DatabaseError::from)?;
        Ok(())
    }

    pub async fn load_agent(&self) -> Result<Option<StoredAgent>, DatabaseError> {
        let book = self.clone();
        blocking(move || book.load_agent_sync()).await
    }

    fn load_agent_sync(&self) -> Result<Option<StoredAgent>, DatabaseError> {
        let connection = self.connection()?;
        connection
            .query_row(
                "SELECT address, ciphertext, nonce, stored_at_ms FROM perps_credentials WHERE id = 1",
                [],
                |row| {
                    Ok(StoredAgent {
                        address: row.get(0)?,
                        ciphertext: row.get(1)?,
                        nonce: row.get(2)?,
                        stored_at_ms: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(DatabaseError::from)
    }

    /// Whether an API wallet was stored and removed.
    pub async fn clear_agent(&self) -> Result<bool, DatabaseError> {
        let book = self.clone();
        blocking(move || book.clear_agent_sync()).await
    }

    fn clear_agent_sync(&self) -> Result<bool, DatabaseError> {
        let connection = self.connection()?;
        let removed = connection
            .execute("DELETE FROM perps_credentials WHERE id = 1", [])
            .map_err(DatabaseError::from)?;
        Ok(removed > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDRESS: &str = "0x1234567890abcdef1234567890abcdef12345678";
    const OTHER_ADDRESS: &str = "0xabcdefabcdefabcdefabcdefabcdefabcdefabcd";

    fn book() -> (tempfile::TempDir, PerpsBook) {
        let directory = tempfile::tempdir().expect("temporary directory");
        let book = PerpsBook::open(&directory.path().join("perps.db")).expect("open the book");
        (directory, book)
    }

    fn new_task(name: &str) -> NewTask {
        NewTask {
            name: name.to_string(),
            address: ADDRESS.to_string(),
            coins: vec!["BTC".to_string(), "ETH".to_string(), "SOL".to_string()],
            enabled: true,
            mode: TradingMode::Paper,
            margin_per_trade_usdc: 50.0,
            max_leverage: 20,
            min_source_notional_usdc: 100.0,
            slippage_pct: 0.003,
            close_slippage_pct: 0.01,
        }
    }

    fn position(
        task_id: i64,
        coin: &str,
        side: PositionSide,
        mode: TradingMode,
    ) -> PerpsPosition {
        PerpsPosition {
            id: 0,
            task_id,
            coin: coin.to_string(),
            side,
            size: 0.00833,
            entry_px: 60_000.0,
            leverage: 10,
            margin_usdc: 50.0,
            mode,
            status: PositionStatus::Open,
            close_reason: None,
            opened_at_ms: 1_700_000_000_000,
            closed_at_ms: None,
            source_tid: 42,
        }
    }

    fn our_fill(position_id: i64, size: f64, price: f64, at_ms: i64) -> OurFill {
        OurFill {
            id: 0,
            task_id: 1,
            position_id,
            coin: "BTC".to_string(),
            side: OrderSide::Sell,
            size,
            price,
            fee_usdc: 0.11,
            realized_pnl_usdc: 2.5,
            reduce_only: true,
            cloid: "0x00000000000000000000000000000001".to_string(),
            oid: Some(77),
            mode: TradingMode::Paper,
            at_ms,
        }
    }

    fn new_signal(task_id: i64, tid: u64) -> NewSignal {
        NewSignal {
            task_id,
            address: ADDRESS.to_string(),
            tid,
            coin: "BTC".to_string(),
            kind: SignalKind::Open,
            px: 60_000.0,
            sz: 0.5,
            time_ms: 1_700_000_000_000,
        }
    }

    #[tokio::test]
    async fn a_task_is_created_read_changed_and_deleted() {
        let (_directory, book) = book();
        let created = book
            .insert_task(new_task("top trader"))
            .await
            .expect("create the task");
        assert!(created.id > 0);
        assert_eq!(created.name, "top trader");
        assert_eq!(created.address, ADDRESS);
        assert_eq!(created.coins, ["BTC", "ETH", "SOL"]);
        assert!(created.enabled);
        assert_eq!(created.mode, TradingMode::Paper);
        assert_eq!(created.margin_per_trade_usdc, 50.0);
        assert_eq!(created.max_leverage, 20);
        assert_eq!(created.min_source_notional_usdc, 100.0);
        assert_eq!(created.slippage_pct, 0.003);
        assert_eq!(created.close_slippage_pct, 0.01);
        assert!(created.created_at_ms > 0);
        assert_eq!(created.updated_at_ms, created.created_at_ms);

        let read = book
            .get_task(created.id)
            .await
            .expect("read the task")
            .expect("the task exists");
        assert_eq!(read, created);

        let mut changed = created.clone();
        changed.name = "renamed".to_string();
        changed.enabled = false;
        changed.mode = TradingMode::Live;
        changed.coins = vec!["BTC".to_string()];
        changed.margin_per_trade_usdc = 75.0;
        changed.max_leverage = 10;
        changed.min_source_notional_usdc = 250.0;
        changed.slippage_pct = 0.005;
        changed.close_slippage_pct = 0.02;
        assert!(book.update_task(changed).await.expect("change the task"));

        let read = book
            .get_task(created.id)
            .await
            .expect("read the changed task")
            .expect("the task exists");
        assert_eq!(read.id, created.id);
        assert_eq!(read.name, "renamed");
        assert!(!read.enabled);
        assert_eq!(read.mode, TradingMode::Live);
        assert_eq!(read.coins, ["BTC"]);
        assert_eq!(read.margin_per_trade_usdc, 75.0);
        assert_eq!(read.max_leverage, 10);
        assert_eq!(read.min_source_notional_usdc, 250.0);
        assert_eq!(read.slippage_pct, 0.005);
        assert_eq!(read.close_slippage_pct, 0.02);
        assert_eq!(read.created_at_ms, created.created_at_ms);
        assert!(read.updated_at_ms >= created.updated_at_ms);

        assert!(book.delete_task(created.id).await.expect("delete the task"));
        assert!(book
            .get_task(created.id)
            .await
            .expect("read the deleted task")
            .is_none());
        assert!(book.list_tasks().await.expect("list tasks").is_empty());
        assert!(!book
            .delete_task(created.id)
            .await
            .expect("delete a task that is gone"));
    }

    #[tokio::test]
    async fn tasks_are_listed_in_the_order_they_were_created() {
        let (_directory, book) = book();
        let first = book.insert_task(new_task("first")).await.expect("first");
        let second = book.insert_task(new_task("second")).await.expect("second");
        assert!(second.id > first.id);
        assert_eq!(book.list_tasks().await.expect("list"), [first, second]);
    }

    #[tokio::test]
    async fn changing_a_task_that_does_not_exist_changes_nothing() {
        let (_directory, book) = book();
        let stored = book.insert_task(new_task("stored")).await.expect("stored");
        let mut unknown = stored.clone();
        unknown.id = stored.id + 1000;
        unknown.name = "ghost".to_string();
        assert!(!book.update_task(unknown).await.expect("update"));
        assert!(book
            .get_task(stored.id + 1000)
            .await
            .expect("read")
            .is_none());
        assert_eq!(book.list_tasks().await.expect("list"), [stored]);
    }

    #[tokio::test]
    async fn a_position_is_created_found_by_market_and_closed() {
        let (_directory, book) = book();
        let task = book.insert_task(new_task("t")).await.expect("task");
        let opened = book
            .insert_position(position(
                task.id,
                "BTC",
                PositionSide::Long,
                TradingMode::Paper,
            ))
            .await
            .expect("create the position");
        assert!(opened.id > 0);

        let found = book
            .position_for_coin("BTC", TradingMode::Paper)
            .await
            .expect("look the position up")
            .expect("the position is found by its market");
        assert_eq!(found, opened);
        assert!(book
            .position_for_coin("ETH", TradingMode::Paper)
            .await
            .expect("another market")
            .is_none());
        assert!(book
            .position_for_coin("BTC", TradingMode::Live)
            .await
            .expect("another mode")
            .is_none());

        let mut closing = opened.clone();
        closing.status = PositionStatus::Closing;
        assert!(book
            .update_position(closing.clone())
            .await
            .expect("mark the position as closing"));
        assert_eq!(
            book.position_for_coin("BTC", TradingMode::Paper)
                .await
                .expect("a closing position is still found")
                .expect("the position"),
            closing
        );

        let mut closed = opened.clone();
        closed.status = PositionStatus::Closed;
        closed.close_reason = Some("source".to_string());
        closed.closed_at_ms = Some(opened.opened_at_ms + 60_000);
        assert!(book
            .update_position(closed.clone())
            .await
            .expect("close the position"));
        assert!(book
            .position_for_coin("BTC", TradingMode::Paper)
            .await
            .expect("a closed position is not found")
            .is_none());
        assert!(book
            .open_positions(None)
            .await
            .expect("no position is open")
            .is_empty());
        assert_eq!(
            book.positions(None, 10).await.expect("history"),
            [closed.clone()]
        );
        assert_eq!(
            book.positions(Some(TradingMode::Paper), 10)
                .await
                .expect("history"),
            [closed]
        );
        assert!(book
            .positions(Some(TradingMode::Live), 10)
            .await
            .expect("history of another mode")
            .is_empty());

        let mut unknown = position(task.id, "BTC", PositionSide::Long, TradingMode::Paper);
        unknown.id = opened.id + 1000;
        unknown.size = 5.0;
        assert!(!book
            .update_position(unknown)
            .await
            .expect("update a position that is gone"));
    }

    #[tokio::test]
    async fn a_position_is_found_by_its_id_whatever_its_status() {
        let (_directory, book) = book();
        let task = book.insert_task(new_task("t")).await.expect("task");
        let opened = book
            .insert_position(position(
                task.id,
                "BTC",
                PositionSide::Long,
                TradingMode::Paper,
            ))
            .await
            .expect("create the position");
        let mut closed = position(task.id, "ETH", PositionSide::Short, TradingMode::Live);
        closed.status = PositionStatus::Closed;
        closed.close_reason = Some("source".to_string());
        closed.closed_at_ms = Some(1_700_000_060_000);
        let closed = book
            .insert_position(closed.clone())
            .await
            .expect("create the closed position");

        assert_eq!(
            book.get_position(opened.id)
                .await
                .expect("read the open position"),
            Some(opened)
        );
        assert_eq!(
            book.get_position(closed.id)
                .await
                .expect("read the closed position"),
            Some(closed.clone())
        );
        assert!(book
            .get_position(closed.id + 1000)
            .await
            .expect("read an unknown position")
            .is_none());
    }

    #[tokio::test]
    async fn open_positions_are_listed_by_mode() {
        let (_directory, book) = book();
        let task = book.insert_task(new_task("t")).await.expect("task");
        let paper_btc = book
            .insert_position(position(
                task.id,
                "BTC",
                PositionSide::Long,
                TradingMode::Paper,
            ))
            .await
            .expect("paper BTC");
        let paper_eth = book
            .insert_position(position(
                task.id,
                "ETH",
                PositionSide::Short,
                TradingMode::Paper,
            ))
            .await
            .expect("paper ETH");
        let live_sol = book
            .insert_position(position(
                task.id,
                "SOL",
                PositionSide::Long,
                TradingMode::Live,
            ))
            .await
            .expect("live SOL");
        let mut closed = position(task.id, "BTC", PositionSide::Short, TradingMode::Live);
        closed.status = PositionStatus::Closed;
        closed.close_reason = Some("source".to_string());
        closed.closed_at_ms = Some(1_700_000_060_000);
        book.insert_position(closed).await.expect("closed BTC");
        let mut closing = position(task.id, "SOL", PositionSide::Short, TradingMode::Paper);
        closing.status = PositionStatus::Closing;
        let closing = book.insert_position(closing).await.expect("closing SOL");

        assert_eq!(
            book.open_positions(None).await.expect("all open"),
            [
                paper_btc.clone(),
                paper_eth.clone(),
                live_sol.clone(),
                closing.clone()
            ]
        );
        assert_eq!(
            book.open_positions(Some(TradingMode::Paper))
                .await
                .expect("paper open"),
            [paper_btc, paper_eth, closing]
        );
        assert_eq!(
            book.open_positions(Some(TradingMode::Live))
                .await
                .expect("live open"),
            [live_sol]
        );
    }

    #[tokio::test]
    async fn our_own_fills_are_recorded_and_listed_newest_first() {
        let (_directory, book) = book();
        let first = book
            .record_fill(our_fill(3, 0.5, 60_000.0, 1_700_000_000_000))
            .await
            .expect("first fill");
        let second = book
            .record_fill(our_fill(3, 0.25, 61_000.0, 1_700_000_060_000))
            .await
            .expect("second fill");
        assert!(first.id > 0);
        assert!(second.id > first.id);
        assert_eq!(first.size, 0.5);
        assert_eq!(first.price, 60_000.0);
        assert_eq!(first.fee_usdc, 0.11);
        assert_eq!(first.realized_pnl_usdc, 2.5);
        assert!(first.reduce_only);
        assert_eq!(first.cloid, "0x00000000000000000000000000000001");
        assert_eq!(first.oid, Some(77));
        assert_eq!(first.side, OrderSide::Sell);
        assert_eq!(first.mode, TradingMode::Paper);
        assert_eq!(first.position_id, 3);
        assert_eq!(first.at_ms, 1_700_000_000_000);

        assert_eq!(book.fills(10).await.expect("all fills"), [second.clone(), first.clone()]);
        assert_eq!(book.fills(1).await.expect("one fill"), [second]);
        assert_eq!(book.fills(0).await.expect("no fill"), []);

        let mut without_oid = our_fill(3, 0.1, 59_000.0, 1_700_000_120_000);
        without_oid.oid = None;
        without_oid.reduce_only = false;
        without_oid.side = OrderSide::Buy;
        without_oid.realized_pnl_usdc = 0.0;
        without_oid.mode = TradingMode::Live;
        let stored = book.record_fill(without_oid).await.expect("opening fill");
        assert_eq!(stored.oid, None);
        assert!(!stored.reduce_only);
        assert_eq!(stored.side, OrderSide::Buy);
        assert_eq!(stored.realized_pnl_usdc, 0.0);
        assert_eq!(stored.mode, TradingMode::Live);
        assert_eq!(
            book.fills(10).await.expect("all fills").len(),
            3,
            "the opening fill is listed too"
        );
    }

    #[tokio::test]
    async fn a_source_fill_is_claimed_once_and_then_finished() {
        let (_directory, book) = book();
        let task = book.insert_task(new_task("t")).await.expect("task");
        let id = book
            .claim_signal(new_signal(task.id, 42))
            .await
            .expect("claim")
            .expect("the first claim is accepted");
        assert!(id > 0);
        assert_eq!(
            book.claim_signal(new_signal(task.id, 42))
                .await
                .expect("claim again"),
            None
        );
        let other_fill = book
            .claim_signal(new_signal(task.id, 43))
            .await
            .expect("another fill")
            .expect("another fill of the same wallet is a new claim");
        let other_wallet = book
            .claim_signal(NewSignal {
                address: OTHER_ADDRESS.to_string(),
                ..new_signal(task.id, 42)
            })
            .await
            .expect("another wallet")
            .expect("the same fill of another wallet is a new claim");
        assert!(other_fill > id);
        assert!(other_wallet > other_fill);

        assert!(book
            .finish_signal(id, "copied", None)
            .await
            .expect("finish"));
        assert!(book
            .finish_signal(other_fill, "skipped", Some("source_too_small"))
            .await
            .expect("finish with a detail"));
        assert!(!book
            .finish_signal(other_wallet + 1000, "copied", None)
            .await
            .expect("finish a signal that is gone"));

        let signals = book.signals(10).await.expect("signals");
        assert_eq!(signals.len(), 3);
        assert_eq!(signals[0].id, other_wallet);
        assert_eq!(signals[1].id, other_fill);
        assert_eq!(signals[2].id, id);
        assert_eq!(signals[2].task_id, task.id);
        assert_eq!(signals[2].address, ADDRESS);
        assert_eq!(signals[2].tid, 42);
        assert_eq!(signals[2].coin, "BTC");
        assert_eq!(signals[2].kind, SignalKind::Open);
        assert_eq!(signals[2].px, 60_000.0);
        assert_eq!(signals[2].sz, 0.5);
        assert_eq!(signals[2].time_ms, 1_700_000_000_000);
        assert!(signals[2].claimed_at_ms > 0);
        assert_eq!(signals[2].outcome.as_deref(), Some("copied"));
        assert_eq!(signals[2].detail, None);
        assert_eq!(signals[1].outcome.as_deref(), Some("skipped"));
        assert_eq!(signals[1].detail.as_deref(), Some("source_too_small"));
        assert_eq!(signals[0].address, OTHER_ADDRESS);
        assert_eq!(signals[0].outcome, None);
        assert_eq!(signals[0].detail, None);
        assert_eq!(book.signals(1).await.expect("one signal"), [signals[0].clone()]);
        assert_eq!(book.signals(0).await.expect("no signal"), []);
    }

    #[tokio::test]
    async fn fills_are_listed_by_mode_newest_first() {
        let (_directory, book) = book();
        let paper_first = book
            .record_fill(our_fill(3, 0.5, 60_000.0, 1_700_000_000_000))
            .await
            .expect("first paper fill");
        let mut live = our_fill(4, 0.25, 61_000.0, 1_700_000_060_000);
        live.mode = TradingMode::Live;
        let live = book.record_fill(live).await.expect("live fill");
        let paper_second = book
            .record_fill(our_fill(3, 0.125, 62_000.0, 1_700_000_120_000))
            .await
            .expect("second paper fill");

        assert_eq!(
            book.fills_in_mode(TradingMode::Paper, 10)
                .await
                .expect("paper fills"),
            [paper_second.clone(), paper_first.clone()]
        );
        assert_eq!(
            book.fills_in_mode(TradingMode::Live, 10)
                .await
                .expect("live fills"),
            [live.clone()]
        );
        // The limit counts the fills of the mode, not the fills of the book.
        assert_eq!(
            book.fills_in_mode(TradingMode::Paper, 1)
                .await
                .expect("one paper fill"),
            [paper_second]
        );
        assert_eq!(
            book.fills_in_mode(TradingMode::Live, 1)
                .await
                .expect("one live fill"),
            [live]
        );
        assert_eq!(
            book.fills_in_mode(TradingMode::Paper, 0)
                .await
                .expect("no paper fill"),
            []
        );
    }

    #[tokio::test]
    async fn signals_are_listed_by_the_mode_of_their_task_newest_first() {
        let (_directory, book) = book();
        let paper_task = book.insert_task(new_task("paper")).await.expect("paper task");
        let live_task = book
            .insert_task(NewTask {
                mode: TradingMode::Live,
                ..new_task("live")
            })
            .await
            .expect("live task");
        let paper_first = book
            .claim_signal(new_signal(paper_task.id, 42))
            .await
            .expect("claim")
            .expect("first paper signal");
        let live = book
            .claim_signal(new_signal(live_task.id, 43))
            .await
            .expect("claim")
            .expect("live signal");
        let paper_second = book
            .claim_signal(new_signal(paper_task.id, 44))
            .await
            .expect("claim")
            .expect("second paper signal");

        let paper = book
            .signals_in_mode(TradingMode::Paper, 10)
            .await
            .expect("paper signals");
        assert_eq!(
            paper.iter().map(|signal| signal.id).collect::<Vec<_>>(),
            [paper_second, paper_first]
        );
        assert!(paper.iter().all(|signal| signal.task_id == paper_task.id));
        assert_eq!(
            book.signals_in_mode(TradingMode::Live, 10)
                .await
                .expect("live signals")
                .iter()
                .map(|signal| signal.id)
                .collect::<Vec<_>>(),
            [live]
        );
        // The limit counts the signals of the mode, not the signals of the book.
        assert_eq!(
            book.signals_in_mode(TradingMode::Paper, 1)
                .await
                .expect("one paper signal")
                .iter()
                .map(|signal| signal.id)
                .collect::<Vec<_>>(),
            [paper_second]
        );
        assert_eq!(
            book.signals_in_mode(TradingMode::Live, 0)
                .await
                .expect("no live signal"),
            []
        );
    }

    #[tokio::test]
    async fn the_api_wallet_is_stored_loaded_replaced_and_cleared() {
        let (_directory, book) = book();
        assert!(book.load_agent().await.expect("load").is_none());
        book.store_agent("sealed-key", "sealed-nonce", ADDRESS)
            .await
            .expect("store");
        let agent = book
            .load_agent()
            .await
            .expect("load")
            .expect("the API wallet is stored");
        assert_eq!(agent.address, ADDRESS);
        assert_eq!(agent.ciphertext, "sealed-key");
        assert_eq!(agent.nonce, "sealed-nonce");
        assert!(agent.stored_at_ms > 0);

        book.store_agent("other-key", "other-nonce", OTHER_ADDRESS)
            .await
            .expect("replace");
        let replaced = book
            .load_agent()
            .await
            .expect("load")
            .expect("the API wallet is stored");
        assert_eq!(replaced.address, OTHER_ADDRESS);
        assert_eq!(replaced.ciphertext, "other-key");
        assert_eq!(replaced.nonce, "other-nonce");

        assert!(book.clear_agent().await.expect("clear"));
        assert!(book.load_agent().await.expect("load").is_none());
        assert!(!book.clear_agent().await.expect("clear again"));
    }

    #[test]
    fn the_stored_api_wallet_prints_neither_its_key_nor_its_address() {
        let agent = StoredAgent {
            address: ADDRESS.to_string(),
            ciphertext: "sealed-key".to_string(),
            nonce: "sealed-nonce".to_string(),
            stored_at_ms: 1_700_000_000_000,
        };
        let printed = format!("{agent:?}");
        for secret in [ADDRESS, "sealed-key", "sealed-nonce"] {
            assert!(!printed.contains(secret), "{printed}");
        }
        assert!(printed.contains("StoredAgent"), "{printed}");
    }

    #[tokio::test]
    async fn opening_the_book_records_its_schema_version() {
        let (directory, book) = book();
        drop(book);
        let connection = rusqlite::Connection::open(directory.path().join("perps.db"))
            .expect("open the store file");
        let (version, min_reader_version): (i64, i64) = connection
            .query_row(
                "SELECT version, min_reader_version FROM store_schema WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("the schema ledger holds a row");
        assert_eq!(version, 1);
        assert_eq!(min_reader_version, 1);
        for table in [
            "perps_tasks",
            "perps_positions",
            "perps_fills",
            "perps_signals",
            "perps_credentials",
        ] {
            let exists: bool = connection
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                    [table],
                    |row| row.get(0),
                )
                .expect("inspect the schema");
            assert!(exists, "{table} is missing");
        }
    }

    #[tokio::test]
    async fn a_reopened_book_holds_everything_it_was_given() {
        let (directory, book) = book();
        let task = book.insert_task(new_task("t")).await.expect("task");
        let opened = book
            .insert_position(position(
                task.id,
                "BTC",
                PositionSide::Long,
                TradingMode::Paper,
            ))
            .await
            .expect("position");
        let fill = book
            .record_fill(our_fill(opened.id, 0.5, 60_000.0, 1_700_000_000_000))
            .await
            .expect("fill");
        let signal = book
            .claim_signal(new_signal(task.id, 42))
            .await
            .expect("claim")
            .expect("claimed");
        book.store_agent("sealed-key", "sealed-nonce", ADDRESS)
            .await
            .expect("store");
        drop(book);

        let reopened =
            PerpsBook::open(&directory.path().join("perps.db")).expect("reopen the book");
        assert_eq!(reopened.list_tasks().await.expect("tasks"), [task.clone()]);
        assert_eq!(
            reopened.open_positions(None).await.expect("positions"),
            [opened.clone()]
        );
        assert_eq!(reopened.fills(10).await.expect("fills"), [fill]);
        assert_eq!(reopened.signals(10).await.expect("signals").len(), 1);
        assert_eq!(
            reopened
                .claim_signal(new_signal(task.id, 42))
                .await
                .expect("claim again"),
            None
        );
        let agent = reopened
            .load_agent()
            .await
            .expect("load")
            .expect("the API wallet is stored");
        assert_eq!(agent.ciphertext, "sealed-key");
        assert_eq!(agent.nonce, "sealed-nonce");
        assert_eq!(agent.address, ADDRESS);
        assert_eq!(reopened.signals(10).await.expect("signals")[0].id, signal);
    }

    #[tokio::test]
    async fn the_wallet_of_a_claimed_fill_can_be_looked_up() {
        let (_directory, book) = book();
        let task = book.insert_task(new_task("t")).await.expect("task");
        let other = book
            .insert_task(NewTask {
                address: OTHER_ADDRESS.to_string(),
                ..new_task("other")
            })
            .await
            .expect("other task");

        assert_eq!(
            book.signal_address(task.id, 42).await.expect("lookup"),
            None,
            "nothing is claimed yet"
        );

        book.claim_signal(new_signal(task.id, 42))
            .await
            .expect("claim");
        book.claim_signal(NewSignal {
            address: OTHER_ADDRESS.to_string(),
            ..new_signal(other.id, 42)
        })
        .await
        .expect("claim for the other wallet");

        assert_eq!(
            book.signal_address(task.id, 42).await.expect("lookup"),
            Some(ADDRESS.to_string())
        );
        assert_eq!(
            book.signal_address(other.id, 42).await.expect("lookup"),
            Some(OTHER_ADDRESS.to_string())
        );
        assert_eq!(
            book.signal_address(task.id, 43).await.expect("an unknown fill"),
            None
        );
        assert_eq!(
            book.signal_address(other.id + 1000, 42)
                .await
                .expect("an unknown task"),
            None
        );
    }
}
