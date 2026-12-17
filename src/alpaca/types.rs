// Type definitions for Alpaca API

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub id: String,
    pub account_number: String,
    pub status: String,
    pub currency: String,
    pub buying_power: String,
    pub cash: String,
    pub portfolio_value: String,
    pub equity: String,
    pub last_equity: String,
    pub long_market_value: String,
    pub short_market_value: String,
    pub initial_margin: String,
    pub maintenance_margin: String,
    #[serde(default)]
    pub daytrade_count: i32,
    #[serde(default)]
    pub pattern_day_trader: bool,
    /// Options trading level approved by Alpaca.
    /// 0 = not approved, 1 = Level 1 (covered calls / cash-secured puts),
    /// 2 = Level 2 (spreads / defined-risk strategies).
    /// None when the field is absent from the API response (e.g. older sub-accounts).
    #[serde(default)]
    pub options_approved_level: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Position {
    pub asset_id: String,
    pub symbol: String,
    pub exchange: String,
    pub asset_class: String,
    pub avg_entry_price: String,
    pub qty: String,
    pub side: String,
    pub market_value: String,
    pub cost_basis: String,
    pub unrealized_pl: String,
    pub unrealized_plpc: String,
    pub unrealized_intraday_pl: String,
    pub unrealized_intraday_plpc: String,
    pub current_price: String,
    pub lastday_price: String,
    pub change_today: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Order {
    pub id: String,
    pub client_order_id: String,
    pub created_at: String,
    pub updated_at: Option<String>,
    pub submitted_at: Option<String>,
    pub filled_at: Option<String>,
    pub expired_at: Option<String>,
    pub canceled_at: Option<String>,
    pub failed_at: Option<String>,
    pub replaced_at: Option<String>,
    pub asset_id: String,
    pub symbol: String,
    pub asset_class: String,
    pub qty: String,
    pub filled_qty: String,
    pub order_type: String,
    pub side: String,
    pub time_in_force: String,
    pub limit_price: Option<String>,
    pub stop_price: Option<String>,
    pub filled_avg_price: Option<String>,
    pub status: String,
    pub extended_hours: bool,
    pub legs: Option<Vec<Order>>,
}

impl Order {
    /// Only these statuses guarantee that no more contracts can execute.
    pub fn is_terminal(&self) -> bool {
        matches!(self.status.as_str(), "filled" | "canceled" | "expired" | "rejected" | "replaced")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderRequest {
    pub symbol: String,
    pub qty: f64,
    pub side: OrderSide,
    pub r#type: OrderType,
    pub time_in_force: TimeInForce,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extended_hours: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_order_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OrderSide {
    Buy,
    Sell,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OrderType {
    Market,
    Limit,
    Stop,
    StopLimit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TimeInForce {
    Day,
    Gtc,  // Good til canceled
    Opg,  // Market on open
    Cls,  // Market on close
    Ioc,  // Immediate or cancel
    Fok,  // Fill or kill
}

/// One session from `/v2/calendar` (only listed days are trading days).
#[derive(Debug, Clone, Deserialize)]
pub struct CalendarDay {
    /// `YYYY-MM-DD`
    pub date: String,
    /// Session open/close, `HH:MM` ET (early closes show e.g. "13:00").
    pub open: String,
    pub close: String,
}

/// Alpaca market clock — is the market currently open?
#[derive(Debug, Clone, Deserialize)]
pub struct Clock {
    pub timestamp: String,
    pub is_open: bool,
    pub next_open: String,
    pub next_close: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Bar {
    pub t: String,  // Timestamp
    pub o: f64,     // Open
    pub h: f64,     // High
    pub l: f64,     // Low
    pub c: f64,     // Close
    pub v: u64,     // Volume
}

#[derive(Debug, Clone, Deserialize)]
pub struct Quote {
    #[serde(default)]
    pub symbol: String,
    #[serde(rename = "bp")]
    pub bid: f64,
    #[serde(rename = "ap")]
    pub ask: f64,
    #[serde(rename = "bs")]
    pub bid_size: i32,
    #[serde(rename = "as")]
    pub ask_size: i32,
    #[serde(rename = "t")]
    pub timestamp: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Trade {
    #[serde(default)]
    pub symbol: String,
    #[serde(rename = "p")]
    pub price: f64,
    #[serde(rename = "s")]
    pub size: i32,
    #[serde(rename = "t")]
    pub timestamp: String,
    #[serde(rename = "x", default)]
    pub exchange: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Snapshot {
    pub symbol: String,
    #[serde(rename = "latestTrade")]
    pub latest_trade: Option<Trade>,
    #[serde(rename = "latestQuote")]
    pub latest_quote: Option<Quote>,
    #[serde(rename = "minuteBar")]
    pub minute_bar: Option<Bar>,
    #[serde(rename = "dailyBar")]
    pub daily_bar: Option<Bar>,
    #[serde(rename = "prevDailyBar")]
    pub prev_daily_bar: Option<Bar>,
}

impl Account {
    /// Parse buying_power as f64; returns None if missing or non-numeric.
    pub fn buying_power_f64(&self) -> Option<f64> { self.buying_power.parse().ok() }
    /// Parse cash as f64.
    pub fn cash_f64(&self) -> Option<f64> { self.cash.parse().ok() }
    /// Parse portfolio_value as f64.
    pub fn portfolio_value_f64(&self) -> Option<f64> { self.portfolio_value.parse().ok() }
    /// Parse equity as f64.
    pub fn equity_f64(&self) -> Option<f64> { self.equity.parse().ok() }
    /// Parse last_equity as f64.
    pub fn last_equity_f64(&self) -> Option<f64> { self.last_equity.parse().ok() }
    /// Parse long_market_value as f64.
    pub fn long_market_value_f64(&self) -> Option<f64> { self.long_market_value.parse().ok() }
    /// Parse short_market_value as f64.
    pub fn short_market_value_f64(&self) -> Option<f64> { self.short_market_value.parse().ok() }
    /// Parse initial_margin as f64.
    pub fn initial_margin_f64(&self) -> Option<f64> { self.initial_margin.parse().ok() }
    /// Parse maintenance_margin as f64.
    pub fn maintenance_margin_f64(&self) -> Option<f64> { self.maintenance_margin.parse().ok() }
    /// Equity change since last close (equity - last_equity); None if either field is non-numeric.
    pub fn daily_pnl_f64(&self) -> Option<f64> {
        Some(self.equity_f64()? - self.last_equity_f64()?)
    }
}

impl Position {
    /// Parse avg_entry_price as f64.
    pub fn avg_entry_price_f64(&self) -> Option<f64> { self.avg_entry_price.parse().ok() }
    /// Parse qty as f64 (negative for short positions).
    pub fn qty_f64(&self) -> Option<f64> { self.qty.parse().ok() }
    /// Parse market_value as f64.
    pub fn market_value_f64(&self) -> Option<f64> { self.market_value.parse().ok() }
    /// Parse cost_basis as f64.
    pub fn cost_basis_f64(&self) -> Option<f64> { self.cost_basis.parse().ok() }
    /// Parse unrealized_pl as f64.
    pub fn unrealized_pl_f64(&self) -> Option<f64> { self.unrealized_pl.parse().ok() }
    /// Parse unrealized_plpc (percent) as f64.
    pub fn unrealized_plpc_f64(&self) -> Option<f64> { self.unrealized_plpc.parse().ok() }
    /// Parse unrealized_intraday_pl as f64.
    pub fn unrealized_intraday_pl_f64(&self) -> Option<f64> { self.unrealized_intraday_pl.parse().ok() }
    /// Parse unrealized_intraday_plpc (percent) as f64.
    pub fn unrealized_intraday_plpc_f64(&self) -> Option<f64> { self.unrealized_intraday_plpc.parse().ok() }
    /// Parse current_price as f64.
    pub fn current_price_f64(&self) -> Option<f64> { self.current_price.parse().ok() }
    /// Parse lastday_price as f64.
    pub fn lastday_price_f64(&self) -> Option<f64> { self.lastday_price.parse().ok() }
    /// Parse change_today (percent) as f64.
    pub fn change_today_f64(&self) -> Option<f64> { self.change_today.parse().ok() }
}

/// Alpaca portfolio history response — equity/P&L time series.
///
/// Returned by `GET /v2/account/portfolio/history`.
/// The parallel arrays (`timestamp`, `equity`, `profit_loss`, `profit_loss_pct`)
/// each have the same length; index *i* corresponds to the same point in time.
#[derive(Debug, Clone, Deserialize)]
pub struct PortfolioHistory {
    /// Unix timestamps (seconds) for each data point.
    pub timestamp: Vec<i64>,
    /// Portfolio equity at each timestamp.
    pub equity: Vec<f64>,
    /// Cumulative P&L (equity – base_value) at each timestamp.
    pub profit_loss: Vec<f64>,
    /// Cumulative P&L as a fraction of base_value (e.g. 0.025 = 2.5%).
    pub profit_loss_pct: Vec<f64>,
    /// Starting equity used as the P&L reference point.
    pub base_value: f64,
    /// Timeframe string returned by Alpaca (e.g. "1D").
    pub timeframe: String,
}

impl PortfolioHistory {
    /// Number of data points in this history.
    pub fn len(&self) -> usize { self.timestamp.len() }

    /// True when there are no data points.
    pub fn is_empty(&self) -> bool { self.timestamp.is_empty() }

    /// Maximum drawdown as a fraction (e.g. 0.05 = 5% drawdown).
    /// Returns 0.0 if the equity series is empty.
    pub fn max_drawdown_pct(&self) -> f64 {
        let mut peak = 0.0f64;
        let mut max_dd = 0.0f64;
        for &eq in &self.equity {
            if eq > peak { peak = eq; }
            if peak > 0.0 {
                let dd = (peak - eq) / peak;
                if dd > max_dd { max_dd = dd; }
            }
        }
        max_dd
    }

    /// Annualised Sharpe ratio computed from daily P&L changes.
    /// Uses 0% risk-free rate for simplicity. Returns 0.0 with < 2 points.
    pub fn sharpe_ratio(&self) -> f64 {
        if self.equity.len() < 2 { return 0.0; }
        let returns: Vec<f64> = self.equity
            .windows(2)
            .filter(|w| w[0] > 0.0)
            .map(|w| (w[1] - w[0]) / w[0])
            .collect();
        if returns.is_empty() { return 0.0; }
        let mean = returns.iter().sum::<f64>() / returns.len() as f64;
        let variance = returns.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / returns.len() as f64;
        let std_dev = variance.sqrt();
        if std_dev == 0.0 { return 0.0; }
        mean / std_dev * (252.0_f64).sqrt()
    }
}

/// A single leg of a multi-leg options order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OptionsLeg {
    /// OCC option symbol, e.g. "AAPL250117C00150000"
    pub symbol: String,
    /// Number of contracts for this leg (always positive).
    pub ratio_qty: u32,
    pub side: OrderSide,
    /// "buy_to_open" | "buy_to_close" | "sell_to_open" | "sell_to_close"
    pub position_intent: String,
}

/// Request body for a single-leg or multi-leg options order.
///
/// Single-leg: populate `symbol`, `qty`, `side`, `position_intent`; leave `order_class` / `legs` absent.
/// Multi-leg:  populate `order_class = "mleg"`, `qty` (units of strategy), and `legs`; leave `symbol`/`side`/`position_intent` absent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OptionsOrderRequest {
    pub r#type: OrderType,
    pub time_in_force: TimeInForce,
    // ── Single-leg fields ──────────────────────────────────────────────────
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qty: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub side: Option<OrderSide>,
    /// Required for options orders: buy_to_open, buy_to_close, sell_to_open, sell_to_close.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position_intent: Option<String>,
    // ── Multi-leg fields ───────────────────────────────────────────────────
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub legs: Option<Vec<OptionsLeg>>,
    /// Net debit (positive) or credit (negative) limit price; None for market orders.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_order_id: Option<String>,
}

/// A single entry from the Alpaca account activity stream.
///
/// The two activity types relevant for option assignment are:
///   - `OPASN` — option assigned (short put exercised against the account)
///   - `OPEXC` — option exercised (long put exercised by the account)
///
/// These are far more reliable than heuristically checking position symbol length,
/// because the plain-equity position appears *after* settlement (T+1) while the
/// activity record appears immediately on assignment date.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountActivity {
    /// Activity type, e.g. `"OPASN"`, `"OPEXC"`, `"FILL"`, `"DIV"`.
    pub activity_type: String,
    /// Alpaca's unique ID for this activity record.
    #[serde(default)]
    pub id: String,
    /// OCC symbol of the option contract involved (present for OPASN / OPEXC).
    #[serde(default)]
    pub symbol: String,
    /// ISO-8601 timestamp of when the activity occurred.
    #[serde(default)]
    pub date: String,
    /// Number of contracts assigned/exercised (positive integer string).
    #[serde(default)]
    pub qty: String,
    /// Strike price at which the option was exercised / assigned (as a decimal string).
    #[serde(default)]
    pub price: String,
    /// Side: "buy" for long (OPEXC), "sell" for short (OPASN put assignment).
    #[serde(default)]
    pub side: String,
    /// Net cash effect on the account.
    #[serde(default)]
    pub net_amount: String,
    /// Per-share price for the underlying delivery.
    #[serde(default)]
    pub per_share_amount: String,
    /// Human-readable description (optional, not always present).
    #[serde(default)]
    pub description: String,
}
