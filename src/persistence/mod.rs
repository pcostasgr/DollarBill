// SQLite persistence for trade history and open positions
//
// `TradeStore::new(path)` opens (or creates) a SQLite database at `path`
// and runs an inline schema migration so callers never need to manage the DB
// schema manually.

use sqlx::{Row, SqlitePool};
use sqlx::sqlite::SqliteConnectOptions;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

// ─── BotStatus ────────────────────────────────────────────────────────────

/// In-session state blob written by `live_bot` to `data/bot_status.json`
/// after every tick.  The dashboard binary reads this file.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BotStatus {
    pub updated_at:           String,
    pub dry_run:              bool,
    pub circuit_broken:       bool,
    pub estimated_daily_loss: f64,
    pub max_daily_loss:       f64,
    pub equity:               f64,
    pub open_position_count:  usize,
    pub session_orders:       usize,
    /// sym → "StrategyName action @ $price  HH:MM:SS"
    pub last_signals:         HashMap<String, String>,
    pub portfolio_delta:      f64,
    pub portfolio_gamma:      f64,
    /// Dollars per one-point (0.01) implied-volatility move.
    pub portfolio_vega:       f64,
    /// Dollars per calendar day.
    pub portfolio_theta:      f64,
}

impl BotStatus {
    /// Atomically write `data/bot_status.json` (best-effort; logs on failure).
    pub fn write(&self) {
        match serde_json::to_string_pretty(self) {
            Ok(json) => {
                let tmp = "data/bot_status.json.tmp";
                if std::fs::write(tmp, &json).is_ok() {
                    let _ = std::fs::rename(tmp, "data/bot_status.json");
                }
            }
            Err(e) => eprintln!("BotStatus serialize error: {}", e),
        }
    }

    /// Load from `data/bot_status.json`, returning `None` if missing/corrupt.
    pub fn read() -> Option<Self> {
        let raw = std::fs::read_to_string("data/bot_status.json").ok()?;
        serde_json::from_str(&raw).ok()
    }
}

// ─── Public record types ──────────────────────────────────────────────────

/// A single trade execution persisted to the database.
#[derive(Debug, Clone)]
pub struct TradeRecord {
    pub symbol:        String,
    /// "buy" | "sell" | "sell_short" | "buy_to_cover" | "tick"
    pub action:        String,
    pub quantity:      f64,
    pub price:         f64,
    pub order_id:      Option<String>,
    pub fill_status:   Option<String>,
    pub strategy:      Option<String>,
    /// Human-readable error description when `fill_status = "rejected"` / `"error"`.
    pub error_message: Option<String>,
    /// RFC-3339 timestamp
    pub timestamp:     String,
    /// Underlying spot price at the moment of fill (None for tick/error records).
    pub spot_price:    Option<f64>,
    /// Implied / historical volatility (annualised) at fill.
    pub iv_at_fill:    Option<f64>,
    /// BSM delta at fill.
    pub delta_at_fill: Option<f64>,
    /// BSM vega at fill.
    pub vega_at_fill:  Option<f64>,
    /// BSM theta at fill (per-day).
    pub theta_at_fill: Option<f64>,
}

/// An open (or recently closed) position.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct PositionLegRecord {
    pub occ_symbol: String,
    /// Negative for a short contract, positive for a long contract.
    pub qty: f64,
    pub entry_price: f64,
}

#[derive(Debug, Clone)]
pub struct PositionRecord {
    pub symbol:            String,
    pub qty:               f64,
    pub entry_price:       f64,
    /// RFC-3339 date of entry
    pub entry_date:        String,
    pub strategy:          Option<String>,
    /// ISO-8601 date when the option expires (None for equity / unknown).
    pub expires_at:        Option<String>,
    /// ATM option premium collected (or paid) at entry — used for P&L close checks.
    pub premium_collected: Option<f64>,
    /// Full OCC symbol for options positions (e.g. "QCOM250509P00120000").
    /// None for equity positions.  Used to issue the correct close order.
    pub occ_symbol:        Option<String>,
    /// Number of times this position has been rolled.  Used to cap roll
    /// attempts and avoid infinite rolling on a declining underlying.
    pub roll_count:        i32,
    /// Actual executed legs; empty for legacy records and equities.
    pub legs:             Vec<PositionLegRecord>,
}

// ─── TradeStore ───────────────────────────────────────────────────────────

/// Persistent trade and position store backed by SQLite.
///
/// # Example
/// ```no_run
/// use dollarbill::persistence::{TradeStore, TradeRecord};
/// # async fn run() {
/// let store = TradeStore::new("data/trades.db").await.unwrap();
/// let rec = TradeRecord {
///     symbol: "AAPL".into(), action: "buy".into(),
///     quantity: 1.0, price: 195.0,
///     order_id: None, fill_status: Some("filled".into()),
///     strategy: Some("Momentum".into()),
///     error_message: None,
///     timestamp: "2025-01-01T09:30:00Z".into(),
///     spot_price: Some(195.0),
///     iv_at_fill: Some(0.32),
///     delta_at_fill: Some(0.45),
///     vega_at_fill: Some(0.08),
///     theta_at_fill: Some(-0.03),
/// };
/// store.insert_trade(&rec).await.unwrap();
/// # }
/// ```
pub struct TradeStore {
    pool: SqlitePool,
}

impl TradeStore {
    /// Wait for pooled connections to close and release their database handles.
    pub async fn close(self) {
        self.pool.close().await;
    }

    /// Open (or create) `db_path` and run schema migrations.
    pub async fn new(db_path: &str) -> Result<Self, sqlx::Error> {
        // Ensure the parent directory exists so SQLite can create the file.
        if let Some(parent) = std::path::Path::new(db_path).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    sqlx::Error::Io(std::io::Error::new(
                        e.kind(),
                        format!("Cannot create database directory '{}': {}", parent.display(), e),
                    ))
                })?;
            }
        }
        // Use SqliteConnectOptions so create_if_missing is honoured on all platforms.
        let opts = SqliteConnectOptions::new()
            .filename(db_path)
            .create_if_missing(true);
        // Each SQLite :memory: connection owns a different database.
        let pool = if db_path == ":memory:" {
            sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect_with(opts).await?
        } else {
            SqlitePool::connect_with(opts).await?
        };
        Self::migrate(&pool).await?;
        Ok(Self { pool })
    }

    /// Idempotent schema migration — safe to call on every start-up.
    async fn migrate(pool: &SqlitePool) -> Result<(), sqlx::Error> {
        // ── Schema version tracking ───────────────────────────────────────
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS schema_version (
                version     INTEGER PRIMARY KEY,
                applied_at  TEXT NOT NULL
            )",
        )
        .execute(pool)
        .await?;

        // ── Core tables ───────────────────────────────────────────────
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS trades (
                id            INTEGER PRIMARY KEY AUTOINCREMENT,
                symbol        TEXT    NOT NULL,
                action        TEXT    NOT NULL,
                quantity      REAL    NOT NULL,
                price         REAL    NOT NULL,
                order_id      TEXT,
                fill_status   TEXT,
                strategy      TEXT,
                error_message TEXT,
                timestamp     TEXT    NOT NULL
            )",
        )
        .execute(pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS positions (
                symbol      TEXT PRIMARY KEY,
                qty         REAL NOT NULL,
                entry_price REAL NOT NULL,
                entry_date  TEXT NOT NULL,
                strategy    TEXT,
                expires_at  TEXT
            )",
        )
        .execute(pool)
        .await?;

        // ── Additive column migrations (ignored if column already exists) ───
        let _ = sqlx::query("ALTER TABLE trades ADD COLUMN error_message TEXT")
            .execute(pool).await;
        let _ = sqlx::query("ALTER TABLE positions ADD COLUMN expires_at TEXT")
            .execute(pool).await;
        let _ = sqlx::query("ALTER TABLE positions ADD COLUMN premium_collected REAL")
            .execute(pool).await;
        let _ = sqlx::query("ALTER TABLE positions ADD COLUMN occ_symbol TEXT")
            .execute(pool).await;
        let _ = sqlx::query("ALTER TABLE positions ADD COLUMN roll_count INTEGER NOT NULL DEFAULT 0")
            .execute(pool).await;
        let _ = sqlx::query("ALTER TABLE positions ADD COLUMN legs_json TEXT NOT NULL DEFAULT '[]'")
            .execute(pool).await;
        // Fill-time snapshot columns (schema v4)
        let _ = sqlx::query("ALTER TABLE trades ADD COLUMN spot_price    REAL").execute(pool).await;
        let _ = sqlx::query("ALTER TABLE trades ADD COLUMN iv_at_fill    REAL").execute(pool).await;
        let _ = sqlx::query("ALTER TABLE trades ADD COLUMN delta_at_fill REAL").execute(pool).await;
        let _ = sqlx::query("ALTER TABLE trades ADD COLUMN vega_at_fill  REAL").execute(pool).await;
        let _ = sqlx::query("ALTER TABLE trades ADD COLUMN theta_at_fill REAL").execute(pool).await;

        // ── Indexes ────────────────────────────────────────────────
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_trades_symbol    ON trades(symbol)"
        ).execute(pool).await?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_trades_timestamp ON trades(timestamp)"
        ).execute(pool).await?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_trades_status    ON trades(fill_status)"
        ).execute(pool).await?;

        // Record this migration run (version = 3, matching Tier 3)
        sqlx::query(
            "INSERT OR IGNORE INTO schema_version (version, applied_at) VALUES (3, datetime('now'))"
        ).execute(pool).await?;

        Ok(())
    }

    /// Insert a new trade execution record.
    pub async fn insert_trade(&self, r: &TradeRecord) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO trades
             (symbol, action, quantity, price, order_id, fill_status, strategy, error_message,
              timestamp, spot_price, iv_at_fill, delta_at_fill, vega_at_fill, theta_at_fill)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        )
        .bind(&r.symbol)
        .bind(&r.action)
        .bind(r.quantity)
        .bind(r.price)
        .bind(&r.order_id)
        .bind(&r.fill_status)
        .bind(&r.strategy)
        .bind(&r.error_message)
        .bind(&r.timestamp)
        .bind(r.spot_price)
        .bind(r.iv_at_fill)
        .bind(r.delta_at_fill)
        .bind(r.vega_at_fill)
        .bind(r.theta_at_fill)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Insert or replace an open position (symbol is the primary key).
    pub async fn upsert_position(&self, p: &PositionRecord) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT OR REPLACE INTO positions
             (symbol, qty, entry_price, entry_date, strategy, expires_at, premium_collected, occ_symbol, roll_count, legs_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )
        .bind(&p.symbol)
        .bind(p.qty)
        .bind(p.entry_price)
        .bind(&p.entry_date)
        .bind(&p.strategy)
        .bind(&p.expires_at)
        .bind(p.premium_collected)
        .bind(&p.occ_symbol)
        .bind(p.roll_count)
        .bind(serde_json::to_string(&p.legs).map_err(|e| sqlx::Error::Encode(Box::new(e)))?)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Remove a position (call when a position is closed or filled).
    pub async fn close_position(&self, symbol: &str) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM positions WHERE symbol = ?1")
            .bind(symbol)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Return all currently open positions.
    pub async fn get_open_positions(&self) -> Result<Vec<PositionRecord>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT symbol, qty, entry_price, entry_date, strategy, expires_at, premium_collected, occ_symbol, roll_count, legs_json FROM positions",
        )
        .fetch_all(&self.pool)
        .await?;

        rows
            .into_iter()
            .map(|row| Ok(PositionRecord {
                symbol:            row.get("symbol"),
                qty:               row.get("qty"),
                entry_price:       row.get("entry_price"),
                entry_date:        row.get("entry_date"),
                strategy:          row.get("strategy"),
                expires_at:        row.get("expires_at"),
                premium_collected: row.get("premium_collected"),
                occ_symbol:        row.get("occ_symbol"),
                roll_count:        row.get::<Option<i32>, _>("roll_count").unwrap_or(0),
                legs: serde_json::from_str(row.get::<&str, _>("legs_json"))
                    .map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
            }))
            .collect()
    }

    /// Return the most recent `limit` trade records, newest first.
    pub async fn get_trade_history(
        &self,
        limit: u32,
    ) -> Result<Vec<TradeRecord>, sqlx::Error> {
        self.query_trade_history(limit, false).await
    }

    /// Return the most recent orders, excluding heartbeat ticks before limiting.
    pub async fn get_recent_orders(&self, limit: u32) -> Result<Vec<TradeRecord>, sqlx::Error> {
        self.query_trade_history(limit, true).await
    }

    async fn query_trade_history(&self, limit: u32, orders_only: bool) -> Result<Vec<TradeRecord>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT symbol, action, quantity, price, order_id, fill_status, strategy, error_message,
                    timestamp, spot_price, iv_at_fill, delta_at_fill, vega_at_fill, theta_at_fill
             FROM trades
             WHERE (?2 = 0 OR action <> 'tick')
             ORDER BY id DESC
             LIMIT ?1",
        )
        .bind(limit)
        .bind(orders_only)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(|row| TradeRecord {
                symbol:        row.get("symbol"),
                action:        row.get("action"),
                quantity:      row.get("quantity"),
                price:         row.get("price"),
                order_id:      row.get("order_id"),
                fill_status:   row.get("fill_status"),
                strategy:      row.get("strategy"),
                error_message: row.get("error_message"),
                timestamp:     row.get("timestamp"),
                spot_price:    row.get("spot_price"),
                iv_at_fill:    row.get("iv_at_fill"),
                delta_at_fill: row.get("delta_at_fill"),
                vega_at_fill:  row.get("vega_at_fill"),
                theta_at_fill: row.get("theta_at_fill"),
            })
            .collect())
    }
}
