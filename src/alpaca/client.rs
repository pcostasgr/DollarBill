// Alpaca API client for paper trading and market data

use std::error::Error;
use std::time::Duration;
use log::{debug, warn, error};
use reqwest::{Client, header, StatusCode};
use serde::{Deserialize, de::DeserializeOwned};
use super::types::*;
use crate::strategies::SignalAction;

const PAPER_TRADING_URL: &str = "https://paper-api.alpaca.markets";
const LIVE_TRADING_URL: &str = "https://api.alpaca.markets";
const MARKET_DATA_URL: &str = "https://data.alpaca.markets";

/// Seconds to wait between order-status polls when confirming a fill.
const FILL_POLL_INTERVAL_SECS: u64 = 2;
/// Maximum number of polls before we give up waiting for a fill.
const FILL_POLL_MAX_ATTEMPTS: u32 = 15;

/// Maximum number of retry attempts for transient HTTP errors.
const MAX_RETRIES: u32 = 3;

/// Returns true for HTTP status codes that are safe to retry.
fn is_transient(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::TOO_MANY_REQUESTS
            | StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::GATEWAY_TIMEOUT
    )
}

#[derive(Clone)]
pub struct AlpacaClient {
    client: Client,
    api_key: String,
    api_secret: String,
    base_url: String,
    data_url: String,
    /// `true` when connected to the live brokerage endpoint (real money).
    live: bool,
}

/// One order leg: (occ_symbol, side, position_intent).
type LegSpec = (String, OrderSide, &'static str);

impl AlpacaClient {
    /// Create a new Alpaca client for paper trading
    /// 
    /// Get your API keys from: https://app.alpaca.markets/paper/dashboard/overview
    /// 
    /// # Example
    /// ```no_run
    /// use dollarbill::alpaca::AlpacaClient;
    ///
    /// let client = AlpacaClient::new(
    ///     "YOUR_API_KEY".to_string(),
    ///     "YOUR_API_SECRET".to_string(),
    /// );
    /// # let _ = client; // silence unused warning in doctest
    /// ```
    pub fn new(api_key: String, api_secret: String) -> Self {
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .expect("Failed to build HTTP client");
        Self {
            client,
            api_key,
            api_secret,
            base_url: PAPER_TRADING_URL.to_string(),
            data_url: MARKET_DATA_URL.to_string(),
            live: false,
        }
    }

    /// Test-only constructor pointing at an arbitrary base URL (a local mock
    /// HTTP server) with a short timeout, so tests never hang for 30s.
    #[cfg(test)]
    pub(crate) fn with_base_url(api_key: String, api_secret: String, base_url: String) -> Self {
        let client = Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .expect("Failed to build HTTP client");
        Self {
            client,
            api_key,
            api_secret,
            base_url,
            data_url: MARKET_DATA_URL.to_string(),
            live: false,
        }
    }

    /// Create client from environment variables.
    ///
    /// Reads `ALPACA_API_KEY` and `ALPACA_API_SECRET`.
    /// Set `APCA_LIVE=1` to connect to the **live** brokerage endpoint
    /// (`https://api.alpaca.markets`) instead of paper trading.
    ///
    /// # Safety
    /// When `APCA_LIVE=1` orders affect **real money**. Triple-check your
    /// keys belong to a live account before setting this variable.
    pub fn from_env() -> Result<Self, Box<dyn Error>> {
        let api_key = std::env::var("ALPACA_API_KEY")
            .map_err(|_| "ALPACA_API_KEY environment variable not set")?;
        let api_secret = std::env::var("ALPACA_API_SECRET")
            .map_err(|_| "ALPACA_API_SECRET environment variable not set")?;

        let live = std::env::var("APCA_LIVE").unwrap_or_default() == "1";
        let base_url = if live {
            eprintln!("⚠️  LIVE TRADING MODE — orders affect real money");
            LIVE_TRADING_URL
        } else {
            PAPER_TRADING_URL
        };

        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .expect("Failed to build HTTP client");
        Ok(Self {
            client,
            api_key,
            api_secret,
            base_url: base_url.to_string(),
            data_url: MARKET_DATA_URL.to_string(),
            live,
        })
    }

    fn build_headers(&self) -> header::HeaderMap {
        let mut headers = header::HeaderMap::new();
        headers.insert("APCA-API-KEY-ID", self.api_key.parse().unwrap());
        headers.insert("APCA-API-SECRET-KEY", self.api_secret.parse().unwrap());
        headers
    }

    async fn get<T: DeserializeOwned>(&self, endpoint: &str) -> Result<T, Box<dyn Error>> {
        let url = format!("{}{}", self.base_url, endpoint);
        self.request_with_retry(|| {
            self.client.get(&url).headers(self.build_headers())
        }).await
    }

    #[allow(dead_code)] // kept for non-order POSTs if needed in future
    async fn post<T: DeserializeOwned>(&self, endpoint: &str, body: &impl serde::Serialize) -> Result<T, Box<dyn Error>> {
        let url = format!("{}{}", self.base_url, endpoint);
        // Serialize body once so we can reuse it across retries
        let json_body = serde_json::to_value(body)?;
        self.request_with_retry(|| {
            self.client.post(&url).headers(self.build_headers()).json(&json_body)
        }).await
    }

    async fn delete<T: DeserializeOwned>(&self, endpoint: &str) -> Result<T, Box<dyn Error>> {
        let url = format!("{}{}", self.base_url, endpoint);
        self.request_with_retry(|| {
            self.client.delete(&url).headers(self.build_headers())
        }).await
    }

    /// Generate a unique `client_order_id` using a monotonic counter.
    ///
    /// Exposed at `pub(crate)` so `order_path::generate_client_order_id` can
    /// reuse the identical implementation instead of duplicating it.
    pub(crate) fn generate_order_id(prefix: &str) -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        format!("db-{}-{}-{:06x}", prefix, ts_ms, seq & 0xff_ffff)
    }

    /// Submit a new order with idempotency protection.
    ///
    /// Unlike `post()`, this method:
    /// 1. Always sets `client_order_id` before the first attempt so Alpaca can
    ///    deduplicate a repeated identical request at the server side.
    /// 2. Does **not** retry on network timeout — a timeout on `POST /v2/orders`
    ///    means the order outcome is ambiguous (the request may already have been
    ///    received by Alpaca). The next iteration's `get_orders("open")` call will
    ///    surface the order if it landed.
    /// 3. Still retries Alpaca 429/50x responses (server-side transient errors
    ///    that guarantee the request never reached the matching engine).
    async fn post_order_safe(&self, body: serde_json::Value) -> Result<Order, Box<dyn Error>> {
        let url = format!("{}/v2/orders", self.base_url);
        let cid = body.get("client_order_id")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();
        let mut last_err: Option<String> = None;

        for attempt in 0..=MAX_RETRIES {
            let result = self.client
                .post(&url)
                .headers(self.build_headers())
                .json(&body)
                .send()
                .await;

            match result {
                Ok(response) => {
                    let status = response.status();
                    if status.is_success() {
                        let data: Order = response.json().await?;
                        return Ok(data);
                    }
                    if is_transient(status) && attempt < MAX_RETRIES {
                        let error_text = response.text().await.unwrap_or_default();
                        eprintln!("⚠️  Transient order-API error {} (attempt {}/{}): {}",
                            status, attempt + 1, MAX_RETRIES, error_text);
                        let delay_ms = 500 * 2u64.pow(attempt);
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                        last_err = Some(format!("API error {}: {}", status, error_text));
                        continue;
                    }
                    let error_text = response.text().await?;
                    return Err(format!("API error {}: {}", status, error_text).into());
                }
                Err(e) if e.is_timeout() || e.is_connect() => {
                    // Ambiguous outcome — the order may have been received. Do NOT retry.
                    return Err(format!(
                        "ORDER_SUBMISSION_TIMEOUT: outcome unknown \
                         (client_order_id={cid}). \
                         Check /v2/orders for this client_order_id before resubmitting."
                    ).into());
                }
                Err(e) => return Err(e.into()),
            }
        }

        Err(last_err.unwrap_or_else(|| "Order submission failed after retries".to_string()).into())
    }

    /// Execute an HTTP request with exponential-backoff retry for transient errors.
    ///
    /// Retries on 429, 502, 503, 504, and network timeouts up to `MAX_RETRIES` times.
    async fn request_with_retry<T, F>(&self, build: F) -> Result<T, Box<dyn Error>>
    where
        T: DeserializeOwned,
        F: Fn() -> reqwest::RequestBuilder,
    {
        let mut last_err: Option<String> = None;

        for attempt in 0..=MAX_RETRIES {
            let result = build().send().await;

            match result {
                Ok(response) => {
                    let status = response.status();
                    if status.is_success() {
                        let bytes = response.bytes().await?;
                        // DELETE /orders/{id} acknowledges cancellation with 204.
                        let body = if status == StatusCode::NO_CONTENT { b"null".as_slice() } else { &bytes };
                        let data = serde_json::from_slice(body).map_err(|e| {
                            let body = String::from_utf8_lossy(&bytes);
                            format!("JSON decode error: {e}\nResponse body: {body}")
                        })?;
                        return Ok(data);
                    }
                    if is_transient(status) && attempt < MAX_RETRIES {
                        let error_text = response.text().await.unwrap_or_default();
                        eprintln!("⚠️  Transient API error {} (attempt {}/{}): {}",
                            status, attempt + 1, MAX_RETRIES, error_text);
                        let delay_ms = 500 * 2u64.pow(attempt);
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                        last_err = Some(format!("API error {}: {}", status, error_text));
                        continue;
                    }
                    let error_text = response.text().await?;
                    return Err(format!("API error {}: {}", status, error_text).into());
                }
                Err(e) => {
                    let is_timeout = e.is_timeout() || e.is_connect();
                    if is_timeout && attempt < MAX_RETRIES {
                        eprintln!("⚠️  Network error (attempt {}/{}): {}",
                            attempt + 1, MAX_RETRIES, e);
                        let delay_ms = 500 * 2u64.pow(attempt);
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                        last_err = Some(e.to_string());
                        continue;
                    }
                    return Err(e.into());
                }
            }
        }

        Err(last_err.unwrap_or_else(|| "Request failed after retries".to_string()).into())
    }

    // ============ Account / Clock Methods ============

    /// Returns `true` when using the **live** brokerage endpoint (real money).
    pub fn is_live(&self) -> bool {
        self.live
    }

    /// Verify that this account has Alpaca options approval at `min_level` or higher.
    ///
    /// Alpaca options levels:
    /// * **Level 1** — covered calls, cash-secured puts (single-leg, defined risk from long stock)
    /// * **Level 2** — vertical spreads, iron condors, and other defined-risk multi-leg strategies
    ///
    /// Returns `Ok(approved_level)` on success.  
    /// Returns `Err` with actionable instructions when the account is not yet approved or
    /// the level is insufficient.
    ///
    /// Apply for options approval at:
    /// <https://app.alpaca.markets> → Account → Options Trading → Apply/Upgrade
    ///
    /// # Example
    /// ```no_run
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let client = dollarbill::alpaca::AlpacaClient::from_env()?;
    /// // Require at least Level 1 before submitting any options order
    /// let level = client.verify_options_approval(1).await?;
    /// println!("Options Tier {} approved", level);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn verify_options_approval(&self, min_level: u8) -> Result<u8, Box<dyn Error>> {
        let account = self.get_account().await?;
        match account.options_approved_level {
            None | Some(0) => Err(
                "This Alpaca account has no options trading approval.\n\
                 To apply: log in at https://app.alpaca.markets → Account → Options Trading → Apply.\n\
                 Level 1 covers cash-secured puts and covered calls.\n\
                 Level 2 covers spreads and iron condors.\n\
                 Approval typically takes 1–2 business days."
                    .into()
            ),
            Some(level) if level < min_level => Err(format!(
                "Options Tier {} is required but this account is approved only for Tier {}.\n\
                 To upgrade: https://app.alpaca.markets → Account → Options Trading → Upgrade.\n\
                 Tier 2 unlocks vertical spreads and iron condors.",
                min_level, level
            ).into()),
            Some(level) => Ok(level),
        }
    }

    /// Get account information
    pub async fn get_account(&self) -> Result<Account, Box<dyn Error>> {
        self.get("/v2/account").await
    }

    /// Fetch recent account activities filtered by type.
    ///
    /// Use `activity_types = &["OPASN", "OPEXC"]` to reliably detect option
    /// assignments and exercises — far more accurate than heuristic symbol-length
    /// checks, because the activity record is written on the assignment date while
    /// the resulting equity position only appears after T+1 settlement.
    ///
    /// `since` is an optional ISO-8601 date string (`"YYYY-MM-DD"`) to limit the
    /// lookback window; `None` returns the last page of activities.
    pub async fn get_account_activities(
        &self,
        activity_types: &[&str],
        since: Option<&str>,
    ) -> Result<Vec<AccountActivity>, Box<dyn Error>> {
        if activity_types.is_empty() {
            return Ok(vec![]);
        }
        let types_param = activity_types.join(",");
        let mut path = format!("/v2/account/activities?activity_types={}", types_param);
        if let Some(date) = since {
            path.push_str(&format!("&after={}", date));
        }
        self.get(&path).await
    }

    /// Get the current market clock (is_open, next_open, next_close).
    pub async fn get_clock(&self) -> Result<Clock, Box<dyn Error>> {
        self.get("/v2/clock").await
    }

    /// Exchange trading days from `start` to `end` inclusive, holidays excluded.
    pub async fn get_trading_calendar(&self, start: chrono::NaiveDate, end: chrono::NaiveDate)
        -> Result<crate::market_data::trading_calendar::TradingCalendar, Box<dyn Error>> {
        let days: Vec<CalendarDay> = self.get(&format!("/v2/calendar?start={start}&end={end}")).await?;
        let dates = days.iter()
            .map(|d| chrono::NaiveDate::parse_from_str(&d.date, "%Y-%m-%d"))
            .collect::<Result<Vec<_>, _>>()?;
        if dates.is_empty() { return Err("empty trading calendar".into()); }
        Ok(crate::market_data::trading_calendar::TradingCalendar::from_days(dates, start, end))
    }

    /// Poll an order until it is filled, failed, or canceled, then return it.
    ///
    /// Polls every `FILL_POLL_INTERVAL_SECS` seconds up to `FILL_POLL_MAX_ATTEMPTS`
    /// times. Returns the final order regardless of terminal status so the caller
    /// can decide how to handle partial fills or rejections.
    pub async fn await_order_fill(&self, order_id: &str) -> Result<Order, Box<dyn Error>> {
        self.await_order_fill_with_policy(order_id, FILL_POLL_MAX_ATTEMPTS,
            Duration::from_secs(FILL_POLL_INTERVAL_SECS)).await
    }

    async fn await_order_fill_with_policy(
        &self, order_id: &str, attempts: u32, interval: Duration,
    ) -> Result<Order, Box<dyn Error>> {
        for _ in 0..attempts {
            let order = self.get_order(order_id).await?;
            if order.is_terminal() {
                return Ok(order);
            }
            tokio::time::sleep(interval).await;
        }
        // Cancellation is asynchronous and can race a fill. Read the final
        // execution quantity after cancellation, including any partial fill.
        if let Err(e) = self.cancel_order(order_id).await {
            warn!("Cancel for {} failed; checking final state: {}", order_id, e);
        }
        for _ in 0..attempts.max(1) {
            let order = self.get_order(order_id).await?;
            if order.is_terminal() { return Ok(order); }
            tokio::time::sleep(interval).await;
        }
        Err(format!("Order {} outcome unresolved after cancel; reconciliation required", order_id).into())
    }

    // ============ Position Methods ============

    /// Get all open positions
    pub async fn get_positions(&self) -> Result<Vec<Position>, Box<dyn Error>> {
        self.get("/v2/positions").await
    }

    /// Get a specific position
    pub async fn get_position(&self, symbol: &str) -> Result<Position, Box<dyn Error>> {
        self.get(&format!("/v2/positions/{}", symbol)).await
    }

    /// Close all positions
    pub async fn close_all_positions(&self) -> Result<Vec<Order>, Box<dyn Error>> {
        self.delete("/v2/positions").await
    }

    /// Close a specific position
    pub async fn close_position(&self, symbol: &str) -> Result<Order, Box<dyn Error>> {
        self.delete(&format!("/v2/positions/{}", symbol)).await
    }

    /// Close every open position (equity or options) whose Alpaca symbol root
    /// matches `underlying`.  Useful for multi-leg strategies where the
    /// individual OCC symbols are not tracked — queries live positions and
    /// closes each matching leg individually.
    ///
    /// Returns one `Result<Order>` per closed leg.
    pub async fn close_positions_for_underlying(
        &self,
        underlying: &str,
    ) -> Vec<Result<Order, Box<dyn Error>>> {
        let positions = match self.get_positions().await {
            Ok(p) => p,
            Err(e) => return vec![Err(e)],
        };
        let mut results = Vec::new();
        for pos in positions {
            // Match equity symbol exactly, or options OCC root (first ≤6 chars trimmed).
            let root = if pos.symbol.len() >= 6 {
                pos.symbol[..6].trim().to_string()
            } else {
                pos.symbol.clone()
            };
            if pos.symbol == underlying || root == underlying {
                results.push(self.close_position(&pos.symbol).await);
            }
        }
        results
    }

    // ============ Order Methods ============

    /// Submit a new order
    /// 
    /// # Example
    /// ```no_run
    /// use dollarbill::alpaca::{AlpacaClient, OrderRequest, OrderSide, OrderType, TimeInForce};
    ///
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let client = AlpacaClient::from_env()?;
    ///
    /// let order = OrderRequest {
    ///     symbol: "TSLA".to_string(),
    ///     qty: 10.0,
    ///     side: OrderSide::Buy,
    ///     r#type: OrderType::Market,
    ///     time_in_force: TimeInForce::Day,
    ///     limit_price: None,
    ///     stop_price: None,
    ///     extended_hours: None,
    ///     client_order_id: None,
    /// };
    ///
    /// let result = client.submit_order(&order).await?;
    /// println!("Order submitted: {:?}", result);
    /// Ok(())
    /// # }
    /// ```
    pub async fn submit_order(&self, order: &OrderRequest) -> Result<Order, Box<dyn Error>> {
        let mut req = order.clone();
        if req.client_order_id.is_none() {
            req.client_order_id = Some(Self::generate_order_id("eq"));
        }
        let body = serde_json::to_value(&req)?;
        self.post_order_safe(body).await
    }

    /// Get all orders (optionally filtered by status)
    pub async fn get_orders(&self, status: Option<&str>) -> Result<Vec<Order>, Box<dyn Error>> {
        let endpoint = if let Some(status) = status {
            format!("/v2/orders?status={}", status)
        } else {
            "/v2/orders".to_string()
        };
        self.get(&endpoint).await
    }

    /// Retrieve up to `limit` orders across all statuses, sorted oldest-first.
    ///
    /// Uses `status=all` which includes open, filled, canceled, and expired orders.
    /// `limit` is capped at 500 by the Alpaca API.
    pub async fn get_all_orders(&self, limit: usize) -> Result<Vec<Order>, Box<dyn Error>> {
        let limit = limit.min(500);
        let endpoint = format!("/v2/orders?status=all&limit={}&direction=asc", limit);
        self.get(&endpoint).await
    }

    /// Portfolio equity/P&L history.
    ///
    /// * `period`    — lookback window: `"1D"`, `"1W"`, `"1M"`, `"3M"`, `"6M"`, `"1A"`, `"all"`.
    ///   Defaults to `"1M"` when `None`.
    /// * `timeframe` — bar size: `"1Min"`, `"5Min"`, `"15Min"`, `"1H"`, `"1D"`.
    ///   Defaults to `"1D"` when `None`.
    ///
    /// # Example
    /// ```no_run
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let client = dollarbill::alpaca::AlpacaClient::from_env()?;
    /// let history = client.get_portfolio_history(Some("3M"), Some("1D")).await?;
    /// println!("Max drawdown: {:.1}%", history.max_drawdown_pct() * 100.0);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn get_portfolio_history(
        &self,
        period: Option<&str>,
        timeframe: Option<&str>,
    ) -> Result<PortfolioHistory, Box<dyn Error>> {
        let period = period.unwrap_or("1M");
        let timeframe = timeframe.unwrap_or("1D");
        let endpoint = format!(
            "/v2/account/portfolio/history?period={}&timeframe={}&extended_hours=false",
            period, timeframe
        );
        self.get(&endpoint).await
    }

    /// Get a specific order by ID
    pub async fn get_order(&self, order_id: &str) -> Result<Order, Box<dyn Error>> {
        self.get(&format!("/v2/orders/{}?nested=true", order_id)).await
    }

    /// Cancel a specific order
    pub async fn cancel_order(&self, order_id: &str) -> Result<(), Box<dyn Error>> {
        let _: serde_json::Value = self.delete(&format!("/v2/orders/{}", order_id)).await?;
        Ok(())
    }

    /// Cancel all orders
    pub async fn cancel_all_orders(&self) -> Result<Vec<Order>, Box<dyn Error>> {
        self.delete("/v2/orders").await
    }

    // ============ Market Data Methods ============

    /// Execute a GET request against the market data URL with retry support.
    async fn data_get<T: DeserializeOwned>(&self, url: &str) -> Result<T, Box<dyn Error>> {
        let url = url.to_string();
        self.request_with_retry(|| {
            self.client.get(&url).headers(self.build_headers())
        }).await
    }

    /// Get latest quote for a symbol
    pub async fn get_latest_quote(&self, symbol: &str) -> Result<Quote, Box<dyn Error>> {
        let url = format!("{}/v2/stocks/{}/quotes/latest", self.data_url, symbol);

        #[derive(Deserialize)]
        struct QuoteResponse {
            quote: Quote,
        }

        let data: QuoteResponse = self.data_get(&url).await?;
        Ok(data.quote)
    }

    /// Get latest trade for a symbol
    pub async fn get_latest_trade(&self, symbol: &str) -> Result<Trade, Box<dyn Error>> {
        let url = format!("{}/v2/stocks/{}/trades/latest", self.data_url, symbol);

        #[derive(Deserialize)]
        struct TradeResponse {
            trade: Trade,
        }

        let data: TradeResponse = self.data_get(&url).await?;
        Ok(data.trade)
    }

    /// Get market snapshot for a symbol (combines latest quote, trade, and bars)
    pub async fn get_snapshot(&self, symbol: &str) -> Result<Snapshot, Box<dyn Error>> {
        let url = format!("{}/v2/stocks/{}/snapshot", self.data_url, symbol);
        self.data_get(&url).await
    }

    /// Get historical bars (OHLCV data)
    pub async fn get_bars(
        &self,
        symbol: &str,
        timeframe: &str,  // "1Min", "5Min", "15Min", "1Hour", "1Day"
        start: &str,       // RFC3339 format: "2021-01-01T00:00:00Z"
        end: Option<&str>,
        limit: Option<i32>,
    ) -> Result<Vec<Bar>, Box<dyn Error>> {
        let mut url = format!(
            "{}/v2/stocks/{}/bars?timeframe={}&start={}&feed=iex",
            self.data_url, symbol, timeframe, start
        );
        
        if let Some(end) = end {
            url.push_str(&format!("&end={}", end));
        }
        if let Some(limit) = limit {
            url.push_str(&format!("&limit={}", limit));
        }

        #[derive(Deserialize)]
        struct BarsResponse {
            bars: Vec<Bar>,
        }

        let data: BarsResponse = self.data_get(&url).await?;
        Ok(data.bars)
    }

    /// Submit a multi-leg options order (iron condor, vertical spread, straddle, etc.).
    ///
    /// Each leg's `symbol` must use OCC format — see [`occ_symbol`] to build it.
    pub async fn submit_options_order(&self, order: &OptionsOrderRequest) -> Result<Order, Box<dyn Error>> {
        let mut req = order.clone();
        if req.client_order_id.is_none() {
            req.client_order_id = Some(Self::generate_order_id("opt"));
        }
        let body = serde_json::to_value(&req)?;
        self.post_order_safe(body).await
    }

    /// Submit once, then wait for a terminal execution report. A canceled
    /// order can still contain fills; callers must inspect executed quantities.
    pub async fn submit_options_order_and_wait(&self, order: &OptionsOrderRequest) -> Result<Order, Box<dyn Error>> {
        let submitted = self.submit_options_order(order).await?;
        if submitted.is_terminal() {
            // Submission responses need not expand multi-leg executions.
            return if order.legs.is_some() { self.get_order(&submitted.id).await } else { Ok(submitted) };
        }
        self.await_order_fill(&submitted.id).await
    }

    /// A close is complete only after the entire requested quantity executed.
    pub async fn close_position_and_wait(&self, symbol: &str) -> Result<Order, Box<dyn Error>> {
        let submitted = self.close_position(symbol).await?;
        let terminal = if submitted.is_terminal() { submitted } else {
            self.await_order_fill(&submitted.id).await?
        };
        if terminal.status != "filled" {
            return Err(format!("Close {} ended {} with {} of {} filled; position must remain tracked",
                symbol, terminal.status, terminal.filled_qty, terminal.qty).into());
        }
        Ok(terminal)
    }

    /// Parse an OCC symbol, then query Alpaca's live options chain to find the nearest
    /// actually-listed contract (by expiry closeness then strike distance).
    /// Returns the original symbol unchanged if parsing fails or the API is unavailable.
    pub async fn resolve_single_leg_occ(&self, occ: &str) -> String {
        self.resolve_single_leg_occ_with(occ, &ContractSearchConfig::default()).await
    }

    /// Resolve `occ` to the nearest listed contract, searching with `cfg`.
    ///
    /// Follows `next_page_token` until the strike/expiry window is exhausted
    /// (or `cfg.max_pages` is hit). The previous version read only the first
    /// 20 results, which Alpaca returns in ascending strike order, so any
    /// target above the 20th listed strike was silently snapped down
    /// (SPY 2026-12-15: target ~690, sold 672).
    pub async fn resolve_single_leg_occ_with(&self, occ: &str, cfg: &ContractSearchConfig) -> String {
        let parts = match crate::alpaca::occ::parse_occ(occ) {
            Some(p) => p,
            None => return occ.to_string(),
        };
        let underlying    = &parts.root;
        let target_strike = parts.strike;
        let opt_type      = if parts.is_call { "call" } else { "put" };
        let expiry        = parts.expiry;

        use chrono::Duration;
        #[derive(Deserialize)]
        struct ContractsResponse {
            option_contracts: Vec<ListedContract>,
            #[serde(default)]
            next_page_token: Option<String>,
        }
        let from = expiry - Duration::days(cfg.expiry_window_days);
        let to   = expiry + Duration::days(cfg.expiry_window_days);
        let strike_lo = (target_strike * (1.0 - cfg.strike_window_pct)).max(0.5);
        let strike_hi = target_strike * (1.0 + cfg.strike_window_pct) + 5.0;
        let base = format!(
            "/v2/options/contracts?underlying_symbols={}&type={}&expiration_date_gte={}&expiration_date_lte={}&strike_price_gte={:.2}&strike_price_lte={:.2}&limit={}&status=active",
            underlying, opt_type, from, to, strike_lo, strike_hi, cfg.page_size
        );

        let mut contracts: Vec<ListedContract> = Vec::new();
        let mut page_token: Option<String> = None;
        for page in 0..cfg.max_pages.max(1) {
            let endpoint = match &page_token {
                Some(t) => format!("{base}&page_token={t}"),
                None => base.clone(),
            };
            match self.get::<ContractsResponse>(&endpoint).await {
                Ok(resp) => {
                    contracts.extend(resp.option_contracts);
                    page_token = resp.next_page_token.filter(|t| !t.is_empty());
                    if page_token.is_none() { break; }
                    if page + 1 == cfg.max_pages.max(1) {
                        warn!("resolve_occ: {} still has more pages after {} — search may be incomplete", occ, cfg.max_pages);
                    }
                }
                Err(e) => {
                    error!("resolve_occ: API call failed for {} ({}): {} — using generated symbol {}", underlying, endpoint, e, occ);
                    return occ.to_string();
                }
            }
        }

        match pick_nearest_contract(&contracts, target_strike, expiry) {
            Some(best) => {
                if best != occ {
                    debug!("Resolved OCC {} → {} (nearest listed contract)", occ, best);
                }
                best
            }
            None => {
                error!("resolve_occ: no contracts returned for {} {} {} strike={} — using generated symbol {}",
                    underlying, expiry, opt_type, target_strike, occ);
                occ.to_string()
            }
        }
    }

    /// Round a strike price to the nearest standard listed option increment.
    /// Equity options list at $0.50 increments below $5, $1 below $25,
    /// $2.50 below $200, and $5 above $200.
    pub fn round_to_standard_strike(strike: f64) -> f64 {
        let increment = if strike < 5.0 {
            0.50
        } else if strike < 25.0 {
            1.0
        } else if strike <= 500.0 {
            5.0   // Most equity monthly options use $5 strike increments
        } else {
            10.0  // High-price stocks/ETFs (SPY >$500, etc.)
        };
        (strike / increment).round() * increment
    }

    /// Build an OCC option symbol from its components.
    ///
    /// # Arguments
    /// * `underlying` — ticker, e.g. `"AAPL"` (padded to 6 chars)
    /// * `expiry_yy/mm/dd` — two-digit year, month, day of expiry
    /// * `is_call` — `true` for call, `false` for put
    /// * `strike` — strike price in dollars, e.g. `150.0` → `"00150000"`
    pub fn occ_symbol(
        underlying: &str,
        expiry_yy: u32,
        expiry_mm: u32,
        expiry_dd: u32,
        is_call: bool,
        strike: f64,
    ) -> String {
        // Encode strike exactly: OCC uses integer thousandths of a dollar.
        // Rounding to exchange increments is the caller's responsibility;
        // `occ_symbol` is a pure encoding function.
        format!(
            "{:<6}{:02}{:02}{:02}{}{:08.0}",
            underlying,
            expiry_yy,
            expiry_mm,
            expiry_dd,
            if is_call { 'C' } else { 'P' },
            strike * 1000.0,
        )
    }

    /// Calculate the OCC expiry-date components `(two-digit year, month, day)` from a
    /// days-to-expiry count, rounded forward to the nearest Friday (standard equity
    /// options expiry day).
    ///
    /// # Example
    /// ```
    /// use dollarbill::alpaca::AlpacaClient;
    /// let (yy, mm, dd) = AlpacaClient::expiry_from_dte(30);
    /// // yy, mm, dd are a valid Friday ≥ 30 calendar days from today
    /// # let _ = (yy, mm, dd);
    /// ```
    pub fn expiry_from_dte(dte: usize) -> (u32, u32, u32) {
        use chrono::{Duration, Local, Datelike};
        let target = Local::now().date_naive() + Duration::days(dte as i64);
        // num_days_from_monday: Mon=0, Tue=1, …, Fri=4, Sat=5, Sun=6
        let dow = target.weekday().num_days_from_monday();
        let days_ahead = if dow <= 4 { 4 - dow } else { 11 - dow };
        let expiry = target + Duration::days(days_ahead as i64);
        ((expiry.year() % 100) as u32, expiry.month(), expiry.day())
    }

    /// Convert a [`SignalAction`] into an [`OptionsOrderRequest`] ready to submit to Alpaca.
    ///
    /// # Arguments
    /// * `signal`      — the strategy signal (BuyCall, SellPut, IronCondor, etc.)
    /// * `underlying`  — ticker symbol, e.g. `"AAPL"`
    /// * `contracts`   — number of contracts (1 contract = 100 shares)
    /// * `limit_price` — net debit/credit to pay/receive; `None` for market execution
    ///
    /// # Returns
    /// `Ok(OptionsOrderRequest)` that can be passed directly to [`submit_options_order`].
    /// Returns `Err` for signals that have no options representation (`NoAction`).
    ///
    /// [`submit_options_order`]: Self::submit_options_order
    pub fn signal_to_options_order(
        signal: &SignalAction,
        underlying: &str,
        contracts: u32,
        limit_price: Option<f64>,
    ) -> Result<OptionsOrderRequest, Box<dyn Error>> {
        let legs = Self::signal_to_legs(signal, underlying)?;
        let order_type = if limit_price.is_some() { OrderType::Limit } else { OrderType::Market };
        if legs.len() == 1 {
            // Single-leg: Alpaca requires symbol, qty, side, position_intent
            let (sym, side, intent) = legs.into_iter().next().unwrap();
            Ok(OptionsOrderRequest {
                r#type: order_type,
                time_in_force: TimeInForce::Day,
                symbol: Some(sym),
                qty: Some(contracts.to_string()),
                side: Some(side),
                position_intent: Some(intent.to_string()),
                order_class: None,
                legs: None,
                limit_price,
                client_order_id: None,
            })
        } else {
            // Multi-leg: qty at top level is required (number of strategy units)
            Ok(OptionsOrderRequest {
                r#type: order_type,
                time_in_force: TimeInForce::Day,
                symbol: None,
                qty: Some(contracts.to_string()),
                side: None,
                position_intent: None,
                order_class: Some("mleg".to_string()),
                legs: Some(legs.into_iter().map(|(sym, side, intent)| OptionsLeg {
                    symbol: sym,
                    ratio_qty: 1,
                    side,
                    position_intent: intent.to_string(),
                }).collect()),
                limit_price,
                client_order_id: None,
            })
        }
    }

    /// Internal: build (occ_symbol, side, position_intent) tuples for each leg.
    fn signal_to_legs(
        signal: &SignalAction,
        underlying: &str,
    ) -> Result<Vec<LegSpec>, Box<dyn Error>> {
        match signal {
            SignalAction::BuyCall { strike, days_to_expiry, .. } => {
                let (yy, mm, dd) = Self::expiry_from_dte(*days_to_expiry);
                Ok(vec![(Self::occ_symbol(underlying, yy, mm, dd, true, *strike),
                          OrderSide::Buy, "buy_to_open")])
            }
            SignalAction::BuyPut { strike, days_to_expiry, .. } => {
                let (yy, mm, dd) = Self::expiry_from_dte(*days_to_expiry);
                Ok(vec![(Self::occ_symbol(underlying, yy, mm, dd, false, *strike),
                          OrderSide::Buy, "buy_to_open")])
            }
            SignalAction::SellCall { strike, days_to_expiry, .. } => {
                let (yy, mm, dd) = Self::expiry_from_dte(*days_to_expiry);
                Ok(vec![(Self::occ_symbol(underlying, yy, mm, dd, true, *strike),
                          OrderSide::Sell, "sell_to_open")])
            }
            SignalAction::SellPut { strike, days_to_expiry, .. } => {
                let (yy, mm, dd) = Self::expiry_from_dte(*days_to_expiry);
                Ok(vec![(Self::occ_symbol(underlying, yy, mm, dd, false, *strike),
                          OrderSide::Sell, "sell_to_open")])
            }
            SignalAction::CreditCallSpread { sell_strike, buy_strike, days_to_expiry } => {
                let (yy, mm, dd) = Self::expiry_from_dte(*days_to_expiry);
                Ok(vec![
                    (Self::occ_symbol(underlying, yy, mm, dd, true, *sell_strike),
                     OrderSide::Sell, "sell_to_open"),
                    (Self::occ_symbol(underlying, yy, mm, dd, true, *buy_strike),
                     OrderSide::Buy, "buy_to_open"),
                ])
            }
            SignalAction::CreditPutSpread { sell_strike, buy_strike, days_to_expiry } => {
                let (yy, mm, dd) = Self::expiry_from_dte(*days_to_expiry);
                Ok(vec![
                    (Self::occ_symbol(underlying, yy, mm, dd, false, *sell_strike),
                     OrderSide::Sell, "sell_to_open"),
                    (Self::occ_symbol(underlying, yy, mm, dd, false, *buy_strike),
                     OrderSide::Buy, "buy_to_open"),
                ])
            }
            SignalAction::IronCondor {
                sell_call_strike, buy_call_strike,
                sell_put_strike,  buy_put_strike,
                days_to_expiry,
            } => {
                let (yy, mm, dd) = Self::expiry_from_dte(*days_to_expiry);
                let scs = Self::round_to_standard_strike(*sell_call_strike);
                let bcs = Self::round_to_standard_strike(*buy_call_strike);
                let sps = Self::round_to_standard_strike(*sell_put_strike);
                let bps = Self::round_to_standard_strike(*buy_put_strike);
                Ok(vec![
                    (Self::occ_symbol(underlying, yy, mm, dd, true,  scs),
                     OrderSide::Sell, "sell_to_open"),
                    (Self::occ_symbol(underlying, yy, mm, dd, true,  bcs),
                     OrderSide::Buy,  "buy_to_open"),
                    (Self::occ_symbol(underlying, yy, mm, dd, false, sps),
                     OrderSide::Sell, "sell_to_open"),
                    (Self::occ_symbol(underlying, yy, mm, dd, false, bps),
                     OrderSide::Buy,  "buy_to_open"),
                ])
            }
            SignalAction::CoveredCall { sell_strike, days_to_expiry } => {
                let (yy, mm, dd) = Self::expiry_from_dte(*days_to_expiry);
                Ok(vec![(Self::occ_symbol(underlying, yy, mm, dd, true, *sell_strike),
                          OrderSide::Sell, "sell_to_open")])
            }
            SignalAction::SellStraddle { strike, days_to_expiry } => {
                let (yy, mm, dd) = Self::expiry_from_dte(*days_to_expiry);
                Ok(vec![
                    (Self::occ_symbol(underlying, yy, mm, dd, true,  *strike),
                     OrderSide::Sell, "sell_to_open"),
                    (Self::occ_symbol(underlying, yy, mm, dd, false, *strike),
                     OrderSide::Sell, "sell_to_open"),
                ])
            }
            SignalAction::BuyStraddle { strike, days_to_expiry } => {
                let (yy, mm, dd) = Self::expiry_from_dte(*days_to_expiry);
                Ok(vec![
                    (Self::occ_symbol(underlying, yy, mm, dd, true,  *strike),
                     OrderSide::Buy, "buy_to_open"),
                    (Self::occ_symbol(underlying, yy, mm, dd, false, *strike),
                     OrderSide::Buy, "buy_to_open"),
                ])
            }
            SignalAction::IronButterfly { center_strike, wing_width, days_to_expiry }
            | SignalAction::LongIronButterfly { center_strike, wing_width, days_to_expiry } => {
                // Short fly sells the body and buys the wings; long fly is the mirror.
                let long = matches!(signal, SignalAction::LongIronButterfly { .. });
                let (body, wing) = if long {
                    ((OrderSide::Buy, "buy_to_open"), (OrderSide::Sell, "sell_to_open"))
                } else {
                    ((OrderSide::Sell, "sell_to_open"), (OrderSide::Buy, "buy_to_open"))
                };
                let (yy, mm, dd) = Self::expiry_from_dte(*days_to_expiry);
                let c = Self::round_to_standard_strike(*center_strike);
                let upper = Self::round_to_standard_strike(*center_strike + *wing_width);
                let lower = Self::round_to_standard_strike((*center_strike - *wing_width).max(0.01));
                Ok(vec![
                    (Self::occ_symbol(underlying, yy, mm, dd, true,  c),     body.0.clone(), body.1),
                    (Self::occ_symbol(underlying, yy, mm, dd, true,  upper), wing.0.clone(), wing.1),
                    (Self::occ_symbol(underlying, yy, mm, dd, false, c),     body.0, body.1),
                    (Self::occ_symbol(underlying, yy, mm, dd, false, lower), wing.0, wing.1),
                ])
            }
            SignalAction::CashSecuredPut { strike, days_to_expiry } => {
                let (yy, mm, dd) = Self::expiry_from_dte(*days_to_expiry);
                Ok(vec![(Self::occ_symbol(underlying, yy, mm, dd, false, *strike),
                          OrderSide::Sell, "sell_to_open")])
            }
            SignalAction::ClosePosition { position_id } => {
                Err(format!("ClosePosition({position_id}) is not an options order signal").into())
            }
            SignalAction::NoAction => {
                Err("NoAction cannot be converted to an order".into())
            }
        }
    }
}


/// Contract-lookup settings (`config/trading_bot_config.json` →
/// `bot_runtime.contract_resolution`).
#[derive(Debug, Clone, serde::Serialize, Deserialize)]
#[serde(default)]
pub struct ContractSearchConfig {
    /// Strike search window around the target, as a fraction of the target strike.
    pub strike_window_pct: f64,
    /// Expiry search window around the target date, in calendar days (±).
    pub expiry_window_days: i64,
    /// Contracts per API page (Alpaca allows up to 10000).
    pub page_size: u32,
    /// Maximum pages to follow per lookup.
    pub max_pages: u32,
    /// Reject an entry if any leg's listed strike is further than this fraction
    /// from the strike the strategy asked for (0 disables the check).
    pub max_strike_drift_pct: f64,
    /// Reject an entry if any leg's listed expiry is further than this many
    /// days from the requested expiry (negative disables the check).
    pub max_expiry_drift_days: i64,
}

impl Default for ContractSearchConfig {
    fn default() -> Self {
        Self {
            strike_window_pct: 0.10,
            expiry_window_days: 7,
            page_size: 1000,
            max_pages: 10,
            max_strike_drift_pct: 0.02,
            max_expiry_drift_days: 4,
        }
    }
}

/// A listed contract as returned by `/v2/options/contracts`.
#[derive(Debug, Clone, Deserialize)]
pub struct ListedContract {
    pub symbol: String,
    pub strike_price: String,
    pub expiration_date: String,
}

/// Pick the listed contract closest to the target: nearest expiry first,
/// then nearest strike. Pure, so it can be tested without the network.
pub fn pick_nearest_contract(
    contracts: &[ListedContract], target_strike: f64, expiry: chrono::NaiveDate,
) -> Option<String> {
    contracts.iter()
        .filter_map(|c| {
            let strike: f64 = c.strike_price.parse().ok()?;
            let exp = chrono::NaiveDate::parse_from_str(&c.expiration_date, "%Y-%m-%d").ok()?;
            Some((c, (exp - expiry).num_days().unsigned_abs(), (strike - target_strike).abs()))
        })
        .min_by(|a, b| a.1.cmp(&b.1).then(a.2.total_cmp(&b.2)))
        .map(|(c, _, _)| c.symbol.clone())
}

/// Check that a resolved leg is still the contract the strategy asked for.
/// Returns a human-readable reason when the listed contract drifted too far.
pub fn check_resolution_drift(requested: &str, resolved: &str, cfg: &ContractSearchConfig) -> Result<(), String> {
    use crate::alpaca::occ::parse_occ;
    let (Some(want), Some(got)) = (parse_occ(requested), parse_occ(resolved)) else {
        return Err(format!("cannot parse {requested} / {resolved}"));
    };
    if want.is_call != got.is_call || want.root != got.root {
        return Err(format!("{requested} resolved to a different contract type {resolved}"));
    }
    if cfg.max_strike_drift_pct > 0.0 && want.strike > 0.0 {
        let drift = (got.strike - want.strike).abs() / want.strike;
        if drift > cfg.max_strike_drift_pct {
            return Err(format!("{requested} → {resolved}: strike {} is {:.1}% from requested {} (max {:.1}%)",
                got.strike, drift * 100.0, want.strike, cfg.max_strike_drift_pct * 100.0));
        }
    }
    if cfg.max_expiry_drift_days >= 0 {
        let days = (got.expiry - want.expiry).num_days().abs();
        if days > cfg.max_expiry_drift_days {
            return Err(format!("{requested} → {resolved}: expiry {} is {} days from requested {} (max {})",
                got.expiry_str, days, want.expiry_str, cfg.max_expiry_drift_days));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore]  // Only run when ALPACA_API_KEY and ALPACA_API_SECRET are set
    async fn test_get_account() {
        let client = AlpacaClient::from_env().expect("Failed to create client from env");
        let account = client.get_account().await.expect("Failed to get account");
        assert!(!account.id.is_empty());
    }

    #[tokio::test]
    #[ignore]
    async fn test_get_positions() {
        let client = AlpacaClient::from_env().expect("Failed to create client from env");
        let _positions = client.get_positions().await.expect("Failed to get positions");
    }

    #[tokio::test]
    #[ignore]
    async fn test_get_latest_quote() {
        let client = AlpacaClient::from_env().expect("Failed to create client from env");
        let quote = client.get_latest_quote("TSLA").await.expect("Failed to get quote");
        assert_eq!(quote.symbol, "TSLA");
    }

    #[test]
    fn test_occ_symbol_call() {
        let sym = AlpacaClient::occ_symbol("AAPL", 25, 1, 17, true, 150.0);
        assert_eq!(sym, "AAPL  250117C00150000");
    }

    #[test]
    fn test_occ_symbol_put() {
        let sym = AlpacaClient::occ_symbol("TSLA", 25, 6, 20, false, 200.0);
        assert_eq!(sym, "TSLA  250620P00200000");
    }

    #[test]
    fn test_occ_symbol_long_ticker() {
        // 6-char ticker should not be padded further
        let sym = AlpacaClient::occ_symbol("GOOGL1", 25, 3, 21, true, 175.5);
        assert_eq!(sym, "GOOGL1250321C00175500");
    }

    #[test]
    fn test_occ_symbol_fractional_strike() {
        // $2.50 strike → "00002500"
        let sym = AlpacaClient::occ_symbol("SPY", 25, 12, 19, false, 2.5);
        assert_eq!(sym, "SPY   251219P00002500");
    }

    #[test]
    fn test_expiry_from_dte_range() {
        // Result must be a valid calendar date (month 1–12, day 1–31, year 0–99).
        let (yy, mm, dd) = AlpacaClient::expiry_from_dte(30);
        assert!(yy <= 99, "two-digit year out of range: {}", yy);
        assert!((1..=12).contains(&mm), "month out of range: {}", mm);
        assert!((1..=31).contains(&dd), "day out of range: {}", dd);
    }

    #[test]
    fn test_expiry_from_dte_is_friday() {
        use chrono::{Datelike, NaiveDate};
        // The returned date must always fall on a Friday.
        for dte in [0usize, 1, 7, 14, 30, 45, 60] {
            let (yy, mm, dd) = AlpacaClient::expiry_from_dte(dte);
            let full_year = 2000 + yy as i32;
            let date = NaiveDate::from_ymd_opt(full_year, mm, dd)
                .expect("invalid date returned by expiry_from_dte");
            assert_eq!(
                date.weekday(),
                chrono::Weekday::Fri,
                "dte={} → {}/{}/{} is not a Friday",
                dte, yy, mm, dd
            );
        }
    }

    // ---- signal_to_options_order tests ----------------------------------------

    #[test]
    fn test_signal_to_options_order_buy_call_single_leg() {
        use crate::strategies::SignalAction;
        let sig = SignalAction::BuyCall { strike: 150.0, days_to_expiry: 30, volatility: 0.3 };
        let req = AlpacaClient::signal_to_options_order(&sig, "AAPL", 1, Some(2.50))
            .expect("should succeed");
        // single-leg: top-level symbol/qty/side
        assert_eq!(req.side, Some(OrderSide::Buy));
        let sym = req.symbol.as_deref().unwrap();
        assert!(sym.contains('C'), "call OCC symbol must contain 'C'");
        assert_eq!(req.qty.as_deref(), Some("1"));
        assert_eq!(req.limit_price, Some(2.50));
    }

    #[test]
    fn test_signal_to_options_order_sell_put_single_leg() {
        use crate::strategies::SignalAction;
        let sig = SignalAction::SellPut { strike: 140.0, days_to_expiry: 45, volatility: 0.25 };
        let req = AlpacaClient::signal_to_options_order(&sig, "AAPL", 2, None)
            .expect("should succeed");
        // single-leg: top-level symbol/qty/side
        assert_eq!(req.side, Some(OrderSide::Sell));
        let sym = req.symbol.as_deref().unwrap();
        assert!(sym.contains('P'), "put OCC symbol must contain 'P'");
        assert_eq!(req.qty.as_deref(), Some("2"));
    }

    #[test]
    fn test_signal_to_options_order_credit_call_spread_two_legs() {
        use crate::strategies::SignalAction;
        let sig = SignalAction::CreditCallSpread {
            sell_strike: 155.0,
            buy_strike: 160.0,
            days_to_expiry: 30,
        };
        let req = AlpacaClient::signal_to_options_order(&sig, "AAPL", 1, Some(-1.50))
            .expect("should succeed");
        let legs = req.legs.as_ref().unwrap();
        assert_eq!(legs.len(), 2);
        assert_eq!(legs[0].side, OrderSide::Sell);
        assert_eq!(legs[1].side, OrderSide::Buy);
        assert_eq!(req.order_class.as_deref(), Some("mleg"));
    }

    #[test]
    fn test_signal_to_options_order_iron_condor_four_legs() {
        use crate::strategies::SignalAction;
        let sig = SignalAction::IronCondor {
            sell_call_strike: 160.0,
            buy_call_strike: 165.0,
            sell_put_strike: 140.0,
            buy_put_strike: 135.0,
            days_to_expiry: 45,
        };
        let req = AlpacaClient::signal_to_options_order(&sig, "SPY", 1, Some(-2.00))
            .expect("should succeed");
        let legs = req.legs.as_ref().unwrap();
        assert_eq!(legs.len(), 4, "iron condor needs exactly 4 legs");
        assert_eq!(req.order_class.as_deref(), Some("mleg"));
        // Leg order: sell call, buy call, sell put, buy put
        assert_eq!(legs[0].side, OrderSide::Sell);
        assert_eq!(legs[1].side, OrderSide::Buy);
        assert_eq!(legs[2].side, OrderSide::Sell);
        assert_eq!(legs[3].side, OrderSide::Buy);
    }

    #[test]
    fn test_signal_to_options_order_no_action_returns_err() {
        use crate::strategies::SignalAction;
        let result = AlpacaClient::signal_to_options_order(
            &SignalAction::NoAction, "AAPL", 1, None,
        );
        assert!(result.is_err(), "NoAction must return Err");
    }

    #[test]
    fn test_signal_to_options_order_covered_call_single_leg() {
        use crate::strategies::SignalAction;
        let sig = SignalAction::CoveredCall { sell_strike: 155.0, days_to_expiry: 14 };
        let req = AlpacaClient::signal_to_options_order(&sig, "AAPL", 1, Some(1.00))
            .expect("should succeed");
        // single-leg: top-level symbol/qty/side
        assert_eq!(req.side, Some(OrderSide::Sell));
        assert_eq!(req.qty.as_deref(), Some("1"));
    }

    // ── New multi-leg variants ─────────────────────────────────────────────────

    #[test]
    fn test_signal_to_options_order_sell_straddle_two_legs() {
        use crate::strategies::SignalAction;
        let sig = SignalAction::SellStraddle { strike: 200.0, days_to_expiry: 30 };
        let req = AlpacaClient::signal_to_options_order(&sig, "TSLA", 1, None)
            .expect("SellStraddle should produce a valid order");
        let legs = req.legs.as_ref().unwrap();
        assert_eq!(legs.len(), 2, "sell straddle needs exactly 2 legs");
        assert_eq!(req.order_class.as_deref(), Some("mleg"));
        // Both legs sell-to-open
        assert!(legs.iter().all(|l| l.side == OrderSide::Sell));
        assert!(legs.iter().all(|l| l.position_intent == "sell_to_open"));
        // One call leg, one put leg
        assert!(legs.iter().any(|l| l.symbol.contains('C')), "must have a call leg");
        assert!(legs.iter().any(|l| l.symbol.contains('P')), "must have a put leg");
        // Both legs reference the same strike (00200000)
        assert!(legs.iter().all(|l| l.symbol.contains("00200000")));
    }

    #[test]
    fn test_signal_to_options_order_buy_straddle_two_legs() {
        use crate::strategies::SignalAction;
        let sig = SignalAction::BuyStraddle { strike: 150.0, days_to_expiry: 21 };
        let req = AlpacaClient::signal_to_options_order(&sig, "AAPL", 1, None)
            .expect("BuyStraddle should produce a valid order");
        let legs = req.legs.as_ref().unwrap();
        assert_eq!(legs.len(), 2, "buy straddle needs exactly 2 legs");
        assert_eq!(req.order_class.as_deref(), Some("mleg"));
        // Both legs buy-to-open
        assert!(legs.iter().all(|l| l.side == OrderSide::Buy));
        assert!(legs.iter().all(|l| l.position_intent == "buy_to_open"));
        // One call, one put
        assert!(legs.iter().any(|l| l.symbol.contains('C')));
        let legs2 = req.legs.as_ref().unwrap();
        assert!(legs2.iter().any(|l| l.symbol.contains('P')));
        // Both at the same strike (00150000)
        assert!(legs2.iter().all(|l| l.symbol.contains("00150000")));
    }

    #[test]
    fn test_signal_to_options_order_iron_butterfly_four_legs() {
        use crate::strategies::SignalAction;
        let sig = SignalAction::IronButterfly {
            center_strike: 400.0,
            wing_width: 10.0,
            days_to_expiry: 14,
        };
        let req = AlpacaClient::signal_to_options_order(&sig, "SPY", 1, Some(-2.00))
            .expect("IronButterfly should produce a valid order");
        let legs = req.legs.as_ref().unwrap();
        assert_eq!(legs.len(), 4, "iron butterfly needs exactly 4 legs");
        assert_eq!(req.order_class.as_deref(), Some("mleg"));
        // Leg order: sell ATM call, buy OTM call, sell ATM put, buy OTM put
        assert_eq!(legs[0].side, OrderSide::Sell); // sell call (ATM)
        assert_eq!(legs[1].side, OrderSide::Buy);  // buy  call (OTM)
        assert_eq!(legs[2].side, OrderSide::Sell); // sell put  (ATM)
        assert_eq!(legs[3].side, OrderSide::Buy);  // buy  put  (OTM)
        // ATM body strikes → 00400000
        assert!(legs[0].symbol.contains("00400000"), "sell-call must be ATM");
        assert!(legs[2].symbol.contains("00400000"), "sell-put must be ATM");
        // OTM wing strikes → 00410000 and 00390000
        assert!(legs[1].symbol.contains("00410000"), "buy-call wing should be center+width");
        assert!(legs[3].symbol.contains("00390000"), "buy-put wing should be center-width");
        // Correct option types
        assert!(legs[0].symbol.contains('C'));
        assert!(legs[1].symbol.contains('C'));
        assert!(legs[2].symbol.contains('P'));
        assert!(legs[3].symbol.contains('P'));
    }

    #[test]
    fn test_signal_to_options_order_cash_secured_put_single_leg() {
        use crate::strategies::SignalAction;
        // Strike = 5% OTM on a $170 stock → 170 * 0.95 = 161.5
        let sig = SignalAction::CashSecuredPut { strike: 161.5, days_to_expiry: 30 };
        let req = AlpacaClient::signal_to_options_order(&sig, "COIN", 1, Some(3.00))
            .expect("CashSecuredPut should produce a valid order");
        // single-leg: top-level symbol/qty/side
        assert_eq!(req.side, Some(OrderSide::Sell));
        let sym = req.symbol.as_deref().unwrap();
        assert!(sym.contains('P'), "must be a put");
        // Strike 161.5 → 00161500
        assert!(sym.contains("00161500"), "OCC strike encoding mismatch");
        assert_eq!(req.limit_price, Some(3.00));
    }
}

#[cfg(test)]
mod resolution_tests {
    use super::*;

    fn contract(sym: &str, strike: &str, exp: &str) -> ListedContract {
        ListedContract { symbol: sym.into(), strike_price: strike.into(), expiration_date: exp.into() }
    }

    #[test]
    fn long_iron_butterfly_buys_body_and_sells_wings() {
        let sig = SignalAction::LongIronButterfly { center_strike: 260.0, wing_width: 13.0, days_to_expiry: 14 };
        let req = AlpacaClient::signal_to_options_order(&sig, "IWM", 1, None).unwrap();
        let legs = req.legs.unwrap();
        assert_eq!(legs.len(), 4);
        // Body (centre call + put) bought, wings sold.
        assert_eq!((legs[0].side.clone(), legs[0].position_intent.as_str()), (OrderSide::Buy, "buy_to_open"));
        assert_eq!((legs[1].side.clone(), legs[1].position_intent.as_str()), (OrderSide::Sell, "sell_to_open"));
        assert_eq!((legs[2].side.clone(), legs[2].position_intent.as_str()), (OrderSide::Buy, "buy_to_open"));
        assert_eq!((legs[3].side.clone(), legs[3].position_intent.as_str()), (OrderSide::Sell, "sell_to_open"));
        assert!(legs[0].symbol.ends_with("C00260000") && legs[1].symbol.ends_with("C00275000"));
        assert!(legs[2].symbol.ends_with("P00260000") && legs[3].symbol.ends_with("P00245000"));
    }

    #[test]
    fn short_iron_butterfly_is_unchanged() {
        let sig = SignalAction::IronButterfly { center_strike: 260.0, wing_width: 13.0, days_to_expiry: 14 };
        let legs = AlpacaClient::signal_to_options_order(&sig, "IWM", 1, None).unwrap().legs.unwrap();
        let sides: Vec<_> = legs.iter().map(|l| l.side.clone()).collect();
        assert_eq!(sides, vec![OrderSide::Sell, OrderSide::Buy, OrderSide::Sell, OrderSide::Buy]);
    }

    #[test]
    fn picks_nearest_expiry_then_nearest_strike() {
        let exp = chrono::NaiveDate::from_ymd_opt(2027, 1, 1).unwrap();
        let cs = vec![
            contract("SPY261228C00690000", "690", "2026-12-28"),
            contract("SPY261231C00689000", "689", "2026-12-31"),
            contract("SPY261231C00690000", "690", "2026-12-31"),
            contract("SPY261231C00691000", "691", "2026-12-31"),
        ];
        assert_eq!(pick_nearest_contract(&cs, 690.0, exp).as_deref(), Some("SPY261231C00690000"));
        assert_eq!(pick_nearest_contract(&[], 690.0, exp), None);
    }

    #[test]
    fn drift_guard_rejects_the_2026_12_15_spy_snap() {
        let cfg = ContractSearchConfig::default();
        // Requested 690 call, got the 672 call (truncated search): 2.6% off → reject.
        let err = check_resolution_drift("SPY270101C00690000", "SPY261228C00672000", &cfg).unwrap_err();
        assert!(err.contains("strike"), "{err}");
        // Same strike, holiday Friday → Thursday expiry: accepted.
        assert!(check_resolution_drift("SPY270101C00690000", "SPY261231C00690000", &cfg).is_ok());
        // Expiry 10 days away: rejected.
        assert!(check_resolution_drift("SPY270101C00690000", "SPY270111C00690000", &cfg).is_err());
        // Call resolved to a put: rejected.
        assert!(check_resolution_drift("SPY270101C00690000", "SPY270101P00690000", &cfg).is_err());
        // Zero / negative thresholds disable the checks.
        let off = ContractSearchConfig { max_strike_drift_pct: 0.0, max_expiry_drift_days: -1, ..cfg };
        assert!(check_resolution_drift("SPY270101C00690000", "SPY270111C00672000", &off).is_ok());
    }
}

/// Mock-HTTP tests for the order-submission path (Adversarial Hardening Plan
/// §3.3 checklist items 1 and 3). Uses a minimal hand-rolled HTTP/1.1 server
/// over a local TCP socket — no real Alpaca API calls, no external mocking
/// crate dependency.
#[cfg(test)]
mod mock_http_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Spawn a mock server that replies to each accepted connection in turn
    /// with the given (status, reason, body) tuples, then stops. Sends
    /// `Connection: close` so reqwest never reuses the socket for the next
    /// canned response.
    async fn spawn_mock_server(responses: Vec<(u16, &'static str, String)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for (status, reason, body) in responses {
                if let Ok((mut socket, _)) = listener.accept().await {
                    let mut buf = [0u8; 8192];
                    // TCP reads can split headers and JSON body. Closing with
                    // unread request bytes resets the connection on Windows.
                    let mut request = Vec::new();
                    loop {
                        let n = socket.read(&mut buf).await.unwrap();
                        if n == 0 { break; }
                        request.extend_from_slice(&buf[..n]);
                        if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                            let headers = String::from_utf8_lossy(&request[..end]);
                            let length = headers.lines().find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            }).unwrap_or(0);
                            if request.len() >= end + 4 + length { break; }
                        }
                    }
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.shutdown().await;
                }
            }
        });
        format!("http://{addr}")
    }

    fn sample_order_request() -> OrderRequest {
        OrderRequest {
            symbol: "AAPL".to_string(),
            qty: 1.0,
            side: OrderSide::Buy,
            r#type: OrderType::Market,
            time_in_force: TimeInForce::Day,
            limit_price: None,
            stop_price: None,
            extended_hours: None,
            client_order_id: None,
        }
    }

    fn sample_order_json(client_order_id: &str) -> String {
        format!(
            r#"{{"id":"ord-1","client_order_id":"{client_order_id}","created_at":"2026-01-01T00:00:00Z",
            "updated_at":null,"submitted_at":null,"filled_at":null,"expired_at":null,"canceled_at":null,
            "failed_at":null,"replaced_at":null,"asset_id":"a1","symbol":"AAPL","asset_class":"us_equity",
            "qty":"1","filled_qty":"0","order_type":"market","side":"buy","time_in_force":"day",
            "limit_price":null,"stop_price":null,"filled_avg_price":null,"status":"accepted",
            "extended_hours":false,"legs":null}}"#
        )
    }

    fn execution_json(status: &str, filled_qty: &str) -> String {
        let mut value: serde_json::Value = serde_json::from_str(&sample_order_json("fill-test")).unwrap();
        value["status"] = status.into();
        value["qty"] = "5".into();
        value["filled_qty"] = filled_qty.into();
        value["filled_avg_price"] = "2.50".into();
        value.to_string()
    }

    #[tokio::test]
    async fn options_submission_waits_for_execution_report() {
        let base = spawn_mock_server(vec![
            (200, "OK", execution_json("accepted", "0")),
            (200, "OK", execution_json("filled", "5")),
        ]).await;
        let client = AlpacaClient::with_base_url("k".into(), "s".into(), base);
        let request = AlpacaClient::signal_to_options_order(
            &SignalAction::SellPut { strike: 100.0, days_to_expiry: 30, volatility: 0.25 },
            "AAPL", 5, None).unwrap();
        let result = client.submit_options_order_and_wait(&request).await.unwrap();
        assert_eq!(result.status, "filled");
        assert_eq!(result.filled_qty, "5");
    }

    #[tokio::test]
    async fn immediate_multi_leg_fill_fetches_nested_executions() {
        let request = AlpacaClient::signal_to_options_order(
            &SignalAction::SellStraddle { strike: 100.0, days_to_expiry: 30 },
            "AAPL", 5, None).unwrap();
        let submitted = execution_json("filled", "5");
        let mut nested: serde_json::Value = serde_json::from_str(&submitted).unwrap();
        nested["legs"] = request.legs.as_ref().unwrap().iter().map(|leg| {
            let mut fill = nested.clone();
            fill["symbol"] = leg.symbol.clone().into();
            fill["side"] = "sell".into();
            fill
        }).collect::<Vec<_>>().into();
        let base = spawn_mock_server(vec![
            (200, "OK", submitted), (200, "OK", nested.to_string()),
        ]).await;
        let client = AlpacaClient::with_base_url("k".into(), "s".into(), base);
        let result = client.submit_options_order_and_wait(&request).await.unwrap();
        let position = super::super::execution::position_from_fill(&result, "AAPL", None, "now").unwrap().unwrap();
        assert_eq!(position.legs.len(), 2);
        assert!(position.legs.iter().all(|leg| leg.qty == -5.0));
    }

    #[tokio::test]
    async fn timeout_cancellation_preserves_partial_executions() {
        let base = spawn_mock_server(vec![
            (200, "OK", execution_json("partially_filled", "2")),
            (204, "No Content", String::new()),
            (200, "OK", execution_json("canceled", "2")),
        ]).await;
        let client = AlpacaClient::with_base_url("k".into(), "s".into(), base);
        let result = client.await_order_fill_with_policy("ord-1", 1, Duration::ZERO).await.unwrap();
        assert_eq!(result.status, "canceled");
        assert_eq!(result.filled_qty, "2");
    }

    #[tokio::test]
    async fn cancel_fill_race_returns_actual_final_execution() {
        let base = spawn_mock_server(vec![
            (200, "OK", execution_json("accepted", "0")),
            (422, "Unprocessable Entity", "already filled".into()),
            (200, "OK", execution_json("filled", "5")),
        ]).await;
        let client = AlpacaClient::with_base_url("k".into(), "s".into(), base);
        let result = client.await_order_fill_with_policy("ord-1", 1, Duration::ZERO).await.unwrap();
        assert_eq!(result.filled_qty, "5");
        assert_eq!(result.status, "filled");
    }

    #[tokio::test]
    async fn unresolved_cancel_is_not_reported_as_completed() {
        let base = spawn_mock_server(vec![
            (200, "OK", execution_json("accepted", "0")),
            (204, "No Content", String::new()),
            (200, "OK", execution_json("pending_cancel", "0")),
        ]).await;
        let client = AlpacaClient::with_base_url("k".into(), "s".into(), base);
        assert!(client.await_order_fill_with_policy("ord-1", 1, Duration::ZERO).await
            .unwrap_err().to_string().contains("unresolved"));
    }

    #[tokio::test]
    async fn rejected_close_does_not_claim_position_is_closed() {
        let base = spawn_mock_server(vec![(200, "OK", execution_json("rejected", "0"))]).await;
        let client = AlpacaClient::with_base_url("k".into(), "s".into(), base);
        assert!(client.close_position_and_wait("AAPL").await.is_err());
    }

    // ── Checklist item 1: Alpaca error codes ───────────────────────────────

    #[tokio::test]
    async fn submit_order_surfaces_422_asset_not_found_without_retry() {
        let body = r#"{"code":40010001,"message":"asset \"INVALIDXYZ\" not found"}"#.to_string();
        let base = spawn_mock_server(vec![(422, "Unprocessable Entity", body)]).await;
        let client = AlpacaClient::with_base_url("k".into(), "s".into(), base);
        let mut order = sample_order_request();
        order.symbol = "INVALIDXYZ".to_string();
        let result = client.submit_order(&order).await;
        let err = result.expect_err("422 must surface as Err, not a fabricated Ok");
        assert!(err.to_string().contains("422"), "error must mention the status code: {err}");
        assert!(err.to_string().to_lowercase().contains("not found"), "error must carry the body: {err}");
    }

    #[tokio::test]
    async fn submit_order_surfaces_403_insufficient_buying_power_without_retry() {
        let body = r#"{"code":40310000,"message":"insufficient buying power"}"#.to_string();
        let base = spawn_mock_server(vec![(403, "Forbidden", body)]).await;
        let client = AlpacaClient::with_base_url("k".into(), "s".into(), base);
        let result = client.submit_order(&sample_order_request()).await;
        let err = result.expect_err("403 must surface as Err");
        assert!(err.to_string().contains("403"), "error must mention the status code: {err}");
    }

    #[tokio::test]
    async fn submit_order_retries_429_then_succeeds() {
        let ok_body = sample_order_json("db-eq-retry-test");
        let base = spawn_mock_server(vec![
            (429, "Too Many Requests", "{}".to_string()),
            (200, "OK", ok_body),
        ]).await;
        let client = AlpacaClient::with_base_url("k".into(), "s".into(), base);
        let order = client.submit_order(&sample_order_request()).await
            .expect("429 must be retried and eventually succeed");
        assert_eq!(order.status, "accepted");
    }

    // ── Checklist item 3: duplicate client_order_id / retry-safety ────────

    #[tokio::test]
    async fn generate_order_id_never_repeats_across_calls() {
        // Directly exercises the id-generation contract documented in
        // ORDER_PATH.md step 6: unique per call, so a retried submission
        // never silently reuses an id in a way that could mask a duplicate.
        let ids: Vec<String> = (0..50).map(|_| AlpacaClient::generate_order_id("eq")).collect();
        let mut unique = ids.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(ids.len(), unique.len(), "generate_order_id produced a duplicate id");
    }

    #[tokio::test]
    async fn no_retry_on_ambiguous_connect_error() {
        // Bind then immediately drop a listener to get a port with nothing
        // listening — every connection attempt gets ECONNREFUSED, the same
        // "outcome unknown" class of error a real network timeout produces.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let base = format!("http://{addr}");
        let client = AlpacaClient::with_base_url("k".into(), "s".into(), base);
        let result = client.submit_order(&sample_order_request()).await;
        let err = result.expect_err("connection failure must surface as Err");
        assert!(
            err.to_string().contains("ORDER_SUBMISSION_TIMEOUT"),
            "connect/timeout errors must be reported as ambiguous, not retried: {err}"
        );
    }

    #[tokio::test]
    async fn resolver_follows_pages_instead_of_snapping_down() {
        // Page 1 mirrors the real 2026-12-15 SPY response: strikes stop at 672
        // and a next_page_token says more exist. The 690 strike is on page 2.
        let page1 = format!(r#"{{"option_contracts":[{}],"next_page_token":"p2"}}"#,
            (653..=672).map(|k| format!(
                r#"{{"symbol":"SPY261231C00{k}000","strike_price":"{k}","expiration_date":"2026-12-31"}}"#))
                .collect::<Vec<_>>().join(","));
        let page2 = format!(r#"{{"option_contracts":[{}],"next_page_token":null}}"#,
            (673..=700).map(|k| format!(
                r#"{{"symbol":"SPY261231C00{k}000","strike_price":"{k}","expiration_date":"2026-12-31"}}"#))
                .collect::<Vec<_>>().join(","));
        let base = spawn_mock_server(vec![(200, "OK", page1), (200, "OK", page2)]).await;
        let client = AlpacaClient::with_base_url("k".into(), "s".into(), base);
        let resolved = client.resolve_single_leg_occ_with("SPY270101C00690000", &ContractSearchConfig::default()).await;
        assert_eq!(resolved, "SPY261231C00690000");
    }
}
