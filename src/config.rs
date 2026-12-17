use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

use crate::models::heston_analytical::IntegrationMethod;

// ═══════════════════════════════════════════════════════════════════════════
// Stock universe config  (config/stocks.json)
// ═══════════════════════════════════════════════════════════════════════════

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StockConfig {
    pub symbol: String,
    pub market: Option<String>,
    pub sector: Option<String>,
    pub enabled: bool,
    pub notes: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StocksConfig {
    pub stocks: Vec<StockConfig>,
}

impl StocksConfig {
    pub fn load_from_file<P: AsRef<Path>>(path: P) -> Result<Self, Box<dyn std::error::Error>> {
        let content = fs::read_to_string(path)?;
        let config: StocksConfig = serde_json::from_str(&content)?;
        Ok(config)
    }

    pub fn enabled_symbols(&self) -> Vec<String> {
        self.stocks
            .iter()
            .filter(|s| s.enabled)
            .map(|s| s.symbol.clone())
            .collect()
    }

    pub fn symbols_by_market(&self, market: &str) -> Vec<String> {
        self.stocks
            .iter()
            .filter(|s| s.enabled && s.market.as_ref().is_some_and(|m| m == market))
            .map(|s| s.symbol.clone())
            .collect()
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// Volatility-surface / pricing config  (config/vol_surface_config.json)
// ═══════════════════════════════════════════════════════════════════════════

/// Top-level wrapper for `config/vol_surface_config.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolSurfaceConfigFile {
    pub volatility_surface: VolSurfaceConfig,
}

/// Integration method tag as it appears in the JSON.
///
/// Use [`VolSurfaceConfig::integration_method()`] to convert to the
/// engine-level [`IntegrationMethod`] enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[derive(Default)]
pub enum IntegrationMethodConfig {
    #[serde(rename = "Carr_Madan")]
    #[default]
    CarrMadan,
    #[serde(rename = "Gauss_Laguerre")]
    GaussLaguerre,
}


/// Analysis sub-section of the vol-surface config.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalysisConfig {
    pub min_strikes_around_atm: usize,
    pub max_strikes_around_atm: usize,
    pub moneyness_tolerance: f64,
}

/// Calibration sub-section of the vol-surface config.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationConfig {
    pub tolerance: f64,
    pub max_iterations: usize,
    pub initial_vol_guess: f64,
}

/// Core volatility-surface / Heston pricing configuration.
///
/// # JSON example
///
/// ```json
/// {
///   "volatility_surface": {
///     "risk_free_rate": 0.05,
///     "integration_method": "Gauss_Laguerre",
///     "gauss_laguerre_nodes": 64,
///     "analysis": { ... },
///     "calibration": { ... }
///   }
/// }
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolSurfaceConfig {
    pub risk_free_rate: f64,

    /// `"Carr_Madan"` or `"Gauss_Laguerre"`.  Defaults to Carr-Madan.
    #[serde(default)]
    pub integration_method: IntegrationMethodConfig,

    /// Number of Gauss-Laguerre nodes (ignored when method is Carr-Madan).
    /// Valid range: 2–128.  Defaults to 32.
    #[serde(default = "default_gl_nodes")]
    pub gauss_laguerre_nodes: usize,

    pub analysis: AnalysisConfig,
    pub calibration: CalibrationConfig,
}

fn default_gl_nodes() -> usize {
    32
}

impl VolSurfaceConfig {
    /// Convert the flat config fields into the engine-level
    /// [`IntegrationMethod`] used by the Heston pricing functions.
    pub fn integration_method(&self) -> IntegrationMethod {
        match self.integration_method {
            IntegrationMethodConfig::CarrMadan => IntegrationMethod::CarrMadan,
            IntegrationMethodConfig::GaussLaguerre => IntegrationMethod::GaussLaguerre {
                nodes: self.gauss_laguerre_nodes.clamp(2, 128),
            },
        }
    }
}

impl VolSurfaceConfigFile {
    /// Load from a JSON file (typically `config/vol_surface_config.json`).
    pub fn load_from_file<P: AsRef<Path>>(path: P) -> Result<Self, Box<dyn std::error::Error>> {
        let content = fs::read_to_string(path)?;
        let config: VolSurfaceConfigFile = serde_json::from_str(&content)?;
        Ok(config)
    }
}

// ═════════════════════════════════════════════════════════════════════════
// Spot price connector config
// ═════════════════════════════════════════════════════════════════════════

/// Which data provider to use when fetching spot price during background
/// Heston recalibration.
///
/// Add a new variant here (and a corresponding fetch implementation in
/// `market_data/spot_price.rs`) to extend the list of supported connectors.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SpotPriceSource {
    /// Alpaca Market Data REST API (`/v2/stocks/{symbol}/trades/latest`).
    /// Requires valid Alpaca API credentials.
    #[default]
    Alpaca,
    /// Yahoo Finance chart API (free, no credentials needed, rate-limited).
    Yahoo,
    /// Finnhub quote API (free tier: 60 calls/min, real-time during market hours).
    /// Requires `DOLLARBILL_FINNHUB_KEY` environment variable.
    Finnhub,
}

// ═════════════════════════════════════════════════════════════════════════
// Live-trading bot runtime config  (config/trading_bot_config.json)
// ═════════════════════════════════════════════════════════════════════════

/// Live-trading parameters loaded from the `"bot_runtime"` key in
/// `config/trading_bot_config.json`.  Every field has a sensible default
/// so the bot starts even if the JSON file is absent or incomplete.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BotRuntimeConfig {
    /// Input freshness and minimum expiry horizon for live market IV.
    #[serde(default)]
    pub live_iv_policy: crate::market_data::options_feed::LiveIvPolicy,
    /// Minimum signal confidence (0–1) required before placing an order.
    #[serde(default = "BotRuntimeConfig::default_min_confidence")]
    pub min_confidence: f64,
    /// Halt new orders once estimated daily spend exceeds this fraction of equity (0–1).
    #[serde(default = "BotRuntimeConfig::default_max_daily_loss_pct")]
    pub max_daily_loss_pct: f64,
    /// Minimum seconds between signals on the same symbol.
    #[serde(default = "BotRuntimeConfig::default_signal_cooldown_secs")]
    pub signal_cooldown_secs: u64,
    /// Rolling price-buffer size (number of ticks to keep per symbol).
    #[serde(default = "BotRuntimeConfig::default_max_price_buf")]
    pub max_price_buf: usize,
    /// Minimum ticks in buffer before HV-21 can be computed (need 22 log-returns).
    #[serde(default = "BotRuntimeConfig::default_min_prices_for_hv")]
    pub min_prices_for_hv: usize,
    /// Close short position when the repriced option value falls to this fraction
    /// of the collected premium (e.g. 0.50 = take profit at 50% of max profit).
    #[serde(default = "BotRuntimeConfig::default_profit_target_pct")]
    pub profit_target_pct: f64,
    /// Close short position when the repriced option value reaches this multiple
    /// of the collected premium (e.g. 2.0 = stop loss at 200% of premium).
    #[serde(default = "BotRuntimeConfig::default_stop_loss_pct")]
    pub stop_loss_pct: f64,
    /// Force-close any open position after this many calendar days regardless of P&L.
    /// Multi-leg structures with capped risk: take profit at this fraction of
    /// the structure's max gain (0–1, exclusive; 0 disables).
    #[serde(default = "BotRuntimeConfig::default_structure_exit_pct")]
    pub structure_profit_pct: f64,
    /// Multi-leg structures with capped risk: stop at this fraction of the
    /// structure's max loss (0–1, exclusive; 0 disables).
    #[serde(default = "BotRuntimeConfig::default_structure_exit_pct")]
    pub structure_stop_pct: f64,
    #[serde(default = "BotRuntimeConfig::default_max_position_days")]
    pub max_position_days: i64,
    /// Minimum HV percentile vs 252-day history required to enter a short-vol
    /// position (0–1). Signals skipped when realized vol is below this floor.
    #[serde(default = "BotRuntimeConfig::default_min_vol_percentile")]
    pub min_vol_percentile: f64,
    /// Auto-close a short-put (CSP) when spot falls within this fraction of the
    /// strike price (e.g. 0.03 = close when spot ≤ strike × 1.03).
    /// Set to 0.0 to disable.
    #[serde(default = "BotRuntimeConfig::default_itm_proximity_pct")]
    pub itm_proximity_pct: f64,
    /// Roll a short-put when spot falls within this fraction of the strike
    /// (e.g. 0.05 = roll when spot ≤ strike × 1.05), but is still outside
    /// `itm_proximity_pct`.  Set to 0.0 to disable rolling.
    #[serde(default = "BotRuntimeConfig::default_roll_trigger_pct")]
    pub roll_trigger_pct: f64,
    /// Target DTE for the replacement leg when rolling out (e.g. 30 → sell
    /// a put expiring ~30 calendar days from today).
    #[serde(default = "BotRuntimeConfig::default_roll_dte_days")]
    pub roll_dte_days: u32,
    /// Maximum number of times a single position may be rolled before the
    /// bot stops rolling and lets the ITM-proximity close handle it.
    #[serde(default = "BotRuntimeConfig::default_max_rolls")]
    pub max_rolls: u32,
    /// Close when this fraction of the entry credit has been captured
    /// (BSM-repriced). Set to 0.0 to disable.
    #[serde(default = "BotRuntimeConfig::default_credit_target_pct")]
    pub credit_target_pct: f64,
    /// Roll/close positions with this many days or fewer to expiry.
    /// Set to 0 to disable.
    #[serde(default = "BotRuntimeConfig::default_roll_before_dte")]
    pub roll_before_dte: u32,
    /// Force-close any short leg whose notional (strike x qty x 100) exceeds
    /// this fraction of equity. Set to 0.0 to disable.
    #[serde(default = "BotRuntimeConfig::default_max_risk_per_symbol_pct")]
    pub max_risk_per_symbol_pct: f64,
    /// Seconds to block re-entry on a symbol after closing its position.
    #[serde(default = "BotRuntimeConfig::default_reentry_cooldown_secs")]
    pub reentry_cooldown_secs: u64,
    /// Minimum seconds a position is held before profit-target exits may fire.
    /// Defensive exits (stop loss, ITM proximity, expiry, concentration) are never delayed.
    /// Set to 0 to disable.
    #[serde(default)]
    pub min_hold_secs: u64,
    /// Maximum collateral per position as a percent of equity (30.0 = 30%).
    #[serde(default = "BotRuntimeConfig::default_max_collateral_pct_per_position")]
    pub max_collateral_pct_per_position: f64,
    /// Which connector to use for fetching spot price during background
    /// Heston recalibration.  Defaults to `"alpaca"`.
    /// Set to `"yahoo"` to use Yahoo Finance (no API key required).
    #[serde(default)]
    pub spot_price_source: SpotPriceSource,
    /// Equity tickers the bot intentionally holds long (e.g. covered-call shares)
    /// and must never auto-liquidate or flag as an unprotected assignment.
    /// Default: empty — every plain-equity position is treated as an accident.
    #[serde(default)]
    pub protected_equity: Vec<String>,
    /// How generated OCC symbols are matched to listed contracts, and how far
    /// a listed contract may drift from the request before the entry is refused.
    #[serde(default)]
    pub contract_resolution: crate::alpaca::client::ContractSearchConfig,
    /// Breakout strategy parameters (structure, wings, DTE, thresholds).
    #[serde(default)]
    pub breakout: crate::strategies::breakout::BreakoutConfig,
    /// Last check of a resolved multi-leg order against live spot.
    #[serde(default)]
    pub entry_checks: crate::risk::entry_checks::EntryCheckConfig,
}

impl BotRuntimeConfig {
    fn default_min_confidence()       -> f64  { 0.60 }
    fn default_max_daily_loss_pct()   -> f64  { 0.05 }
    fn default_signal_cooldown_secs() -> u64  { 300  }
    fn default_max_price_buf()        -> usize { 50  }
    fn default_min_prices_for_hv()    -> usize { 22  }
    fn default_profit_target_pct()    -> f64  { 0.50 }
    fn default_stop_loss_pct()        -> f64  { 2.00 }
    fn default_max_position_days()    -> i64  { 21   }
    fn default_structure_exit_pct()   -> f64  { 0.50 }
    fn default_min_vol_percentile()   -> f64  { 0.40 }
    fn default_itm_proximity_pct()     -> f64  { 0.03 }
    fn default_roll_trigger_pct()      -> f64  { 0.05 }
    fn default_roll_dte_days()         -> u32  { 30   }
    fn default_max_rolls()             -> u32  { 2    }
    fn default_credit_target_pct()     -> f64  { 0.50 }
    fn default_roll_before_dte()       -> u32  { 21   }
    fn default_max_risk_per_symbol_pct() -> f64 { 0.06 }
    fn default_reentry_cooldown_secs() -> u64 { 300 }
    fn default_max_collateral_pct_per_position() -> f64 { 30.0 }
}

impl Default for BotRuntimeConfig {
    fn default() -> Self {
        Self {
            live_iv_policy: Default::default(),
            min_confidence:       Self::default_min_confidence(),
            max_daily_loss_pct:   Self::default_max_daily_loss_pct(),
            signal_cooldown_secs: Self::default_signal_cooldown_secs(),
            max_price_buf:        Self::default_max_price_buf(),
            min_prices_for_hv:    Self::default_min_prices_for_hv(),
            profit_target_pct:    Self::default_profit_target_pct(),
            stop_loss_pct:        Self::default_stop_loss_pct(),
            structure_profit_pct: Self::default_structure_exit_pct(),
            structure_stop_pct:   Self::default_structure_exit_pct(),
            max_position_days:    Self::default_max_position_days(),
            min_vol_percentile:   Self::default_min_vol_percentile(),
            itm_proximity_pct:    Self::default_itm_proximity_pct(),
            roll_trigger_pct:     Self::default_roll_trigger_pct(),
            roll_dte_days:        Self::default_roll_dte_days(),
            max_rolls:            Self::default_max_rolls(),
            credit_target_pct:    Self::default_credit_target_pct(),
            roll_before_dte:      Self::default_roll_before_dte(),
            max_risk_per_symbol_pct: Self::default_max_risk_per_symbol_pct(),
            reentry_cooldown_secs: Self::default_reentry_cooldown_secs(),
            min_hold_secs:        0,
            max_collateral_pct_per_position: Self::default_max_collateral_pct_per_position(),
            spot_price_source:    SpotPriceSource::default(),
            protected_equity:     Vec::new(),
            contract_resolution:  Default::default(),
            breakout:             Default::default(),
            entry_checks:         Default::default(),
        }
    }
}

/// Top-level wrapper matching `config/trading_bot_config.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TradingBotConfigFile {
    /// Runtime parameters used by the live-trading bot.
    #[serde(default)]
    pub bot_runtime: BotRuntimeConfig,
    /// Email alert settings.
    #[serde(default)]
    pub alerts: AlertConfig,
}

impl TradingBotConfigFile {
    /// Load runtime config from `config/trading_bot_config.json`.
    ///
    /// Falls back to [`BotRuntimeConfig::default`] on any file or parse error
    /// so the bot always starts with safe defaults.
    pub fn load() -> BotRuntimeConfig {
        let path = "config/trading_bot_config.json";
        match fs::read_to_string(path) {
            Ok(content) => serde_json::from_str::<TradingBotConfigFile>(&content)
                .map(|f| f.bot_runtime)
                .unwrap_or_else(|e| {
                    log::warn!("trading_bot_config.json parse error: {} -- using defaults", e);
                    BotRuntimeConfig::default()
                }),
            Err(_) => {
                log::warn!("config/trading_bot_config.json not found -- using defaults");
                BotRuntimeConfig::default()
            }
        }
    }

    /// Load alert config from `config/trading_bot_config.json`.
    /// Returns `AlertConfig::default()` (disabled) on any error.
    pub fn load_alerts() -> AlertConfig {
        let path = "config/trading_bot_config.json";
        match fs::read_to_string(path) {
            Ok(content) => serde_json::from_str::<TradingBotConfigFile>(&content)
                .map(|f| f.alerts)
                .unwrap_or_default(),
            Err(_) => AlertConfig::default(),
        }
    }
}

// ═════════════════════════════════════════════════════════════════════════
// Email alert config  (config/trading_bot_config.json → "alerts")
// ═════════════════════════════════════════════════════════════════════════

/// Email alerting settings.  Set `enabled = true` and fill in the SMTP
/// fields to receive emails on circuit-breaker trips, fills, and
/// stream disconnects.
///
/// **Password:** leave `smtp_password` empty and set the
/// `DOLLARBILL_SMTP_PASSWORD` environment variable instead — keeps
/// credentials out of the config file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlertConfig {
    /// Master switch — no emails are sent when false (default).
    #[serde(default)]
    pub enabled: bool,
    /// SMTP server hostname.  Default: `"smtp.gmail.com"`.
    #[serde(default = "AlertConfig::default_smtp_host")]
    pub smtp_host: String,
    /// SMTP port.  587 → STARTTLS (default).  465 → implicit TLS (SMTPS).
    #[serde(default = "AlertConfig::default_smtp_port")]
    pub smtp_port: u16,
    /// SMTP login username (usually your email address).
    #[serde(default)]
    pub smtp_user: String,
    /// SMTP password — prefer leaving this empty and using the
    /// `DOLLARBILL_SMTP_PASSWORD` env var instead.
    #[serde(default)]
    pub smtp_password: String,
    /// `From:` address, e.g. `"DollarBill Bot <you@gmail.com>"`.
    #[serde(default)]
    pub from: String,
    /// `To:` address that receives the alerts.
    #[serde(default)]
    pub to: String,
    /// Use implicit TLS (SMTPS, port 465) instead of STARTTLS (port 587).
    #[serde(default)]
    pub use_smtps: bool,
    /// Send email when circuit breaker trips.
    #[serde(default = "AlertConfig::default_true")]
    pub on_circuit_breaker: bool,
    /// Send email on every confirmed fill (can be noisy — disabled by default).
    #[serde(default)]
    pub on_fill: bool,
    /// Send a warning email when daily spend approaches the limit.
    #[serde(default = "AlertConfig::default_true")]
    pub on_daily_loss: bool,
    /// Send email when the Alpaca stream permanently disconnects.
    #[serde(default = "AlertConfig::default_true")]
    pub on_disconnect: bool,
    /// Fraction of daily-loss limit at which the warning email is triggered
    /// (e.g. `0.80` = alert at 80% consumed).
    #[serde(default = "AlertConfig::default_daily_loss_alert_pct")]
    pub daily_loss_alert_pct: f64,
}

impl AlertConfig {
    fn default_smtp_host()           -> String { "smtp.gmail.com".into() }
    fn default_smtp_port()           -> u16   { 587 }
    fn default_true()                -> bool   { true }
    fn default_daily_loss_alert_pct() -> f64  { 0.80 }
}

impl Default for AlertConfig {
    fn default() -> Self {
        Self {
            enabled:                false,
            smtp_host:              Self::default_smtp_host(),
            smtp_port:              Self::default_smtp_port(),
            smtp_user:              String::new(),
            smtp_password:          String::new(),
            from:                   String::new(),
            to:                     String::new(),
            use_smtps:              false,
            on_circuit_breaker:     true,
            on_fill:                false,
            on_daily_loss:          true,
            on_disconnect:          true,
            daily_loss_alert_pct:   0.80,
        }
    }
}
#[cfg(test)]
mod shipped_bot_config_tests {
    use super::*;

    /// The shipped config must parse, and its new sections must be read
    /// (not silently replaced by defaults on a parse error).
    #[test]
    fn shipped_trading_bot_config_parses_new_sections() {
        let text = include_str!("../config/trading_bot_config.json");
        let file: TradingBotConfigFile = serde_json::from_str(text).expect("config must parse");
        let rt = file.bot_runtime;
        assert_eq!(rt.breakout.breakout_structure,
            crate::strategies::breakout::BreakoutStructure::LongIronButterfly);
        assert_eq!(rt.breakout.breakout_dte, 14);
        assert_eq!(rt.contract_resolution.page_size, 1000);
        assert!(rt.contract_resolution.max_strike_drift_pct > 0.0);
    }
}
