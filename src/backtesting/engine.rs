// Backtesting engine - orchestrates historical simulation

use crate::backtesting::position::{Position, PositionStatus, OptionType};
use crate::backtesting::trade::{Trade, TradeType};
use crate::backtesting::metrics::{BacktestResult, PerformanceMetrics, EquityCurve};
use crate::backtesting::ledger::Ledger;
use crate::backtesting::margin::{naked_call_margin, naked_put_margin, has_sufficient_margin};
use crate::models::american::{american_call_binomial, american_put_binomial, BinomialConfig, ExerciseStyle};
use crate::models::bs_mod::{black_scholes_merton_call, black_scholes_merton_put};
use crate::market_data::csv_loader::HistoricalDay;
use crate::portfolio::{PortfolioManager, PortfolioConfig, SizingMethod, AllocationMethod, RiskLimits};
use crate::strategies::SignalAction;
use crate::risk::{DailyRiskLimits, GuardAction, check_all as risk_check_all, ManagedPosition, ManagementAction, ManagementConfig, manage_open_positions};
use crate::alpaca::AlpacaClient;

/// How the bid-ask spread (and market impact) scales beyond a flat percentage.
///
/// All models start from `bid_ask_spread_percent / 2` as the one-way half-spread.
#[derive(Debug, Clone)]
pub enum SlippageModel {
    /// Constant half-spread — the same percentage regardless of volatility or size.
    /// This is the original behaviour and the default.
    Fixed,

    /// Half-spread grows linearly with realised volatility relative to a 25% baseline.
    /// spread = base * (1 + multiplier * (vol / 0.25 − 1)).
    /// `multiplier = 1.0` means at 50% vol you pay 3× the base spread.
    VolatilityScaled { multiplier: f64 },

    /// Square-root market-impact model commonly used in option markets.
    /// impact_bps is added on top of the flat spread for every √lot traded.
    /// spread = base + (impact_bps / 10_000) × √contracts
    SizeImpact { impact_bps: f64 },

    /// Panic-widening model: below `normal_vol` the spread is the base rate;
    /// above it the spread widens as (vol / normal_vol)^panic_exponent, simulating
    /// the liquidity drought during market panics (e.g. VIX 80 in March 2020).
    ///
    /// Example: normal_vol=0.20, panic_exponent=2.0 → at vol=0.80 (4×)
    /// the spread is 16× wider, matching typical bid-ask blow-out in a crash.
    PanicWidening {
        /// Annualised vol below which the spread stays at the base rate.
        normal_vol: f64,
        /// Exponent applied to (vol / normal_vol) when vol > normal_vol.
        /// 1.5 = moderate widening; 2.0 = severe panic widening.
        panic_exponent: f64,
    },

    /// Full market-impact model combining three real-world liquidity effects:
    ///
    /// 1. **Cap-class multiplier** — small/illiquid stocks have intrinsically
    ///    wider spreads.  `cap_multiplier = 1.0` for large-caps (SPY, AAPL),
    ///    `3.0` for micro-caps or thinly traded names.
    ///
    /// 2. **√-contract size impact** — large orders move the market proportional
    ///    to the square-root of the number of contracts traded.
    ///    `size_impact_bps` bps are added per √lot.
    ///
    /// 3. **Panic widening** — when realised vol exceeds `normal_vol` the
    ///    combined base+size spread is multiplied by (vol/normal_vol)^panic_exponent.
    ///
    /// Formula:
    ///   base  = (bid_ask_spread_percent / 200) × cap_multiplier
    ///   size  = (size_impact_bps / 10_000) × √contracts
    ///   panic = if vol > normal_vol { (vol/normal_vol)^panic_exponent } else { 1 }
    ///   half_spread = (base + size) × panic
    FullMarketImpact {
        /// Base spread multiplier for illiquidity class (1.0 = large-cap, 3.0 = small-cap).
        cap_multiplier: f64,
        /// Market impact in basis points per √contract traded.
        size_impact_bps: f64,
        /// Annualised vol threshold below which no panic widening occurs.
        normal_vol: f64,
        /// Exponent applied to (vol / normal_vol) when vol > normal_vol.
        panic_exponent: f64,
    },
}

/// Models what fraction of a requested order actually executes.
///
/// In liquid markets orders fill completely; during a panic, market depth
/// dries up and the effective fill rate drops — a large vol-seller in
/// March 2020 might only fill 60% of the desired contracts before the market
/// moved away.
#[derive(Debug, Clone)]
pub enum PartialFillModel {
    /// All orders execute completely (default; original behaviour).
    AlwaysFull,

    /// Fill rate scales down as volatility rises above `normal_vol`.
    ///
    /// fill_rate = clamp(normal_vol / vol, min_fill_rate, 1.0)
    ///
    /// Example: normal_vol=0.25, min_fill_rate=0.30, vol=0.80
    ///   → fill_rate = clamp(0.25/0.80, 0.30, 1.0) = 0.313 (31% fill).
    VolScaled {
        /// At or below this vol the fill rate is 1.0.
        normal_vol: f64,
        /// Floor for the fill fraction even in the worst panic (e.g. 0.25 = 25%).
        min_fill_rate: f64,
    },
}

impl PartialFillModel {
    /// Compute the fill fraction [0, 1] for a given realised volatility.
    pub fn fill_rate(&self, volatility: f64) -> f64 {
        match self {
            Self::AlwaysFull => 1.0,
            Self::VolScaled { normal_vol, min_fill_rate } => {
                if volatility <= *normal_vol {
                    1.0
                } else {
                    (normal_vol / volatility).clamp(*min_fill_rate, 1.0)
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct TradingCosts {
    /// Flat commission charged per contract on every leg, entry and exit.
    /// Typical range: $0.50 (low-cost broker) to $2.50 (full service).
    pub commission_per_contract: f64,
    /// Base bid-ask spread as a % of the option mid-price (round-trip = 2× this half).
    /// Typical range: 0.5% (liquid large-cap) to 5% (illiquid small-cap).
    pub bid_ask_spread_percent: f64,
    /// Controls how slippage scales beyond the flat spread.
    pub slippage_model: SlippageModel,
    /// Controls what fraction of the desired order size actually fills.
    /// `AlwaysFull` (default) gives the original 100%-fill behaviour.
    pub partial_fill_model: PartialFillModel,
}

impl TradingCosts {
    /// One-way half-spread fraction to apply to the mid price.
    ///
    /// Buying: fill = mid × (1 + half_spread)
    /// Selling: fill = mid × (1 − half_spread)
    pub fn half_spread(&self, volatility: f64, contracts: i32) -> f64 {
        let base = self.bid_ask_spread_percent / 200.0;  // half of the full spread %
        match &self.slippage_model {
            SlippageModel::Fixed => base,
            SlippageModel::VolatilityScaled { multiplier } => {
                let vol_ratio = (volatility / 0.25).clamp(0.5, 5.0);
                base * (1.0 + multiplier * (vol_ratio - 1.0).max(0.0))
            }
            SlippageModel::SizeImpact { impact_bps } => {
                let impact = (impact_bps / 10_000.0) * (contracts.max(1) as f64).sqrt();
                base + impact
            }
            SlippageModel::PanicWidening { normal_vol, panic_exponent } => {
                if volatility <= *normal_vol {
                    base
                } else {
                    let vol_ratio = (volatility / normal_vol).min(10.0);
                    base * vol_ratio.powf(*panic_exponent)
                }
            }
            SlippageModel::FullMarketImpact {
                cap_multiplier,
                size_impact_bps,
                normal_vol,
                panic_exponent,
            } => {
                let illiq_base = (self.bid_ask_spread_percent / 200.0) * cap_multiplier;
                let size_impact = (size_impact_bps / 10_000.0)
                    * (contracts.max(1) as f64).sqrt();
                let panic_mult = if volatility > *normal_vol {
                    (volatility / normal_vol).min(10.0).powf(*panic_exponent)
                } else {
                    1.0
                };
                (illiq_base + size_impact) * panic_mult
            }
        }
    }

    /// Effective fill price given the mid-market price and trade direction.
    pub fn fill_price(&self, mid: f64, is_buying: bool, volatility: f64, contracts: i32) -> f64 {
        let h = self.half_spread(volatility, contracts);
        if is_buying { mid * (1.0 + h) } else { mid * (1.0 - h) }
    }

    /// One-way slippage cost in dollars: how much you lose to the spread on a single leg.
    pub fn one_way_slippage(&self, mid: f64, contracts: i32, volatility: f64) -> f64 {
        let h = self.half_spread(volatility, contracts);
        mid * contracts.abs() as f64 * 100.0 * h
    }

    /// Total commission for a trade with the given number of contracts.
    pub fn commission_for(&self, contracts: i32) -> f64 {
        self.commission_per_contract * contracts.abs() as f64
    }

    /// Effective number of contracts to fill after applying the partial-fill model.
    /// Returns a value in [0, requested]; may be 0 in extreme panic with VolScaled.
    pub fn apply_partial_fill(&self, requested: i32, volatility: f64) -> i32 {
        let rate = self.partial_fill_model.fill_rate(volatility);
        ((requested.abs() as f64 * rate).floor() as i32).max(0)
    }
}

impl Default for TradingCosts {
    fn default() -> Self {
        Self {
            commission_per_contract: 1.0,   // $1 per contract
            bid_ask_spread_percent: 1.0,    // 1% spread (realistic for SPY options)
            slippage_model: SlippageModel::Fixed,
            partial_fill_model: PartialFillModel::AlwaysFull,
        }
    }
}

#[derive(Debug, Clone)]
pub struct BacktestConfig {
    pub initial_capital: f64,
    pub trading_costs: TradingCosts,  // Replace flat commission with realistic costs
    pub risk_free_rate: f64,
    pub max_positions: usize,
    pub position_size_pct: f64,  // Percentage of capital per position (used if no portfolio manager)
    pub days_to_expiry: usize,  // Option expiration in days
    pub max_days_hold: usize,  // Maximum days to hold before forced close
    pub stop_loss_pct: Option<f64>,  // Optional stop loss for long positions
    pub take_profit_pct: Option<f64>,  // Optional take profit for long positions
    /// Short-position take-profit: close when option price drops to
    /// `entry_price × (1 − short_take_profit_pct / 100)`.  `50.0` = exit at 50% max-profit.
    pub short_take_profit_pct: Option<f64>,
    /// Short-position stop-loss: close when option price rises to
    /// `entry_price × (1 + short_stop_loss_pct / 100)`. `200.0` = exit when option is 3× entry.
    pub short_stop_loss_pct: Option<f64>,
    pub use_portfolio_management: bool,  // Enable portfolio-based position sizing and risk limits
    /// Continuous annual dividend yield for the underlying asset.  Passed to the
    /// CRR binomial tree when pricing American options so early-exercise is
    /// correctly penalised for high-dividend stocks.  Default 0.0 (no dividends).
    pub dividend_yield: f64,
    /// Intra-day risk guards: daily drawdown circuit breaker and max-daily-trades cap.
    /// These mirror the same limits enforced by the live bot, so backtested results
    /// reflect what the live bot would actually have been allowed to do.
    /// `Default::default()` applies a 5% daily drawdown breaker with no trade cap.
    pub daily_risk_limits: DailyRiskLimits,
    /// Maximum notional value of a single new position as a fraction of current
    /// total equity (e.g. `0.20` = 20%).  Mirrors the Alpaca buying-power check
    /// done in the live bot.  `None` disables the check (original behaviour).
    pub max_position_notional_pct: Option<f64>,
}

impl Default for BacktestConfig {
    fn default() -> Self {
        Self {
            initial_capital: 100_000.0,
            trading_costs: TradingCosts::default(),
            risk_free_rate: 0.05,
            max_positions: 10,
            position_size_pct: 10.0,
            days_to_expiry: 30,  // 30-day options
            max_days_hold: 21,  // Close after 21 days (70% of expiry)
            stop_loss_pct: Some(50.0),  // 50% stop loss (long positions)
            take_profit_pct: Some(100.0),  // 100% take profit (long positions)
            // Standard short-options management rules (TastyTrade / CBOE conventions)
            short_take_profit_pct: Some(50.0), // Close short at 50% of max profit
            short_stop_loss_pct: Some(200.0),  // Stop short when option reaches 3× entry
            use_portfolio_management: false,  // Disabled by default for backward compatibility
            dividend_yield: 0.0,
            daily_risk_limits: DailyRiskLimits::default(),
            max_position_notional_pct: None,
        }
    }
}

pub struct BacktestEngine {
    config: BacktestConfig,
    portfolio_manager: Option<PortfolioManager>,
    positions: Vec<Position>,
    trades: Vec<Trade>,
    equity_curve: EquityCurve,
    current_capital: f64,
    /// Exact-precision accounting ledger (parallel to `current_capital`).
    pub ledger: Ledger,
    position_counter: usize,
    /// Equity recorded at the start of each simulated calendar day (for drawdown guard).
    start_of_day_equity: f64,
    /// Number of entries opened on the current simulated calendar day (for trade-cap guard).
    daily_trades_taken: usize,
    /// The calendar date of the last simulated day (YYYY-MM-DD string).
    current_sim_date: String,
}

impl BacktestEngine {
    /// Effective fill price — prefers actual vol and contract count.
    fn effective_price_ctx(&self, mid: f64, is_buying: bool, vol: f64, contracts: i32) -> f64 {
        self.config.trading_costs.fill_price(mid, is_buying, vol, contracts)
    }

    /// Total commission for `contracts` lots (already the sum, not per-contract).
    fn calculate_commission(&self, contracts: i32) -> f64 {
        self.config.trading_costs.commission_for(contracts)
    }
    pub fn new(config: BacktestConfig) -> Self {
        let portfolio_manager = if config.use_portfolio_management {
            Some(PortfolioManager::new(PortfolioConfig {
                initial_capital: config.initial_capital,
                max_risk_per_trade: 2.0,
                max_position_pct: 10.0,
                sizing_method: SizingMethod::VolatilityBased,
                allocation_method: AllocationMethod::RiskParity,
                risk_limits: RiskLimits::default(),
            }))
        } else {
            None
        };
        
        let initial = config.initial_capital;
        Self {
            current_capital: initial,
            ledger: Ledger::new(initial),
            config,
            portfolio_manager,
            positions: Vec::new(),
            trades: Vec::new(),
            equity_curve: EquityCurve::new(),
            position_counter: 0,
            start_of_day_equity: initial,
            daily_trades_taken: 0,
            current_sim_date: String::new(),
        }
    }
    
    /// Create a new backtest engine with custom portfolio configuration
    pub fn new_with_portfolio(config: BacktestConfig, portfolio_config: PortfolioConfig) -> Self {
        let initial = config.initial_capital;
        Self {
            current_capital: initial,
            ledger: Ledger::new(initial),
            config,
            portfolio_manager: Some(PortfolioManager::new(portfolio_config)),
            positions: Vec::new(),
            trades: Vec::new(),
            equity_curve: EquityCurve::new(),
            position_counter: 0,
            start_of_day_equity: initial,
            daily_trades_taken: 0,
            current_sim_date: String::new(),
        }
    }

    /// Advance the simulated calendar to `date`.  Resets per-day counters when
    /// the date changes — mirrors the live bot's daily-reset logic.
    fn advance_sim_day(&mut self, date: &str) {
        if self.current_sim_date != date {
            self.current_sim_date = date.to_string();
            let total_equity = self.total_equity();
            self.start_of_day_equity = total_equity;
            self.daily_trades_taken = 0;
        }
    }

    /// Check all intra-day risk guards.  Returns `true` if new entries are allowed.
    fn risk_guards_allow_entry(&self) -> bool {
        let total_equity = self.total_equity();
        risk_check_all(
            self.start_of_day_equity,
            total_equity,
            self.daily_trades_taken,
            &self.config.daily_risk_limits,
        ).allows_entry()
    }
    
    /// Run backtest on historical data with a simple volatility strategy
    /// Buys calls when IV is low, sells when IV normalizes
    pub fn run_simple_strategy(
        &mut self,
        symbol: &str,
        mut historical_data: Vec<HistoricalDay>,
        volatility_threshold: f64,  // IV threshold for entry
    ) -> BacktestResult {
        if historical_data.is_empty() {
            return self.generate_result(symbol, "N/A".to_string(), "N/A".to_string());
        }
        
        historical_data.sort_by(|a, b| a.date.cmp(&b.date));
        // Safety: the empty-data guard above guarantees at least one element.
        let start_date = historical_data.first()
            .expect("non-empty after guard").date.clone();
        let end_date = historical_data.last()
            .expect("non-empty after guard").date.clone();
        
        // Calculate historical volatility for each day
        let hist_vols = self.calculate_rolling_volatility(&historical_data, 20);
        
        // Iterate through each day
        for (day_idx, day) in historical_data.iter().enumerate() {
            let spot = day.close;
            
            // Don't open new positions if we're too close to the end of backtest
            let days_remaining = historical_data.len().saturating_sub(day_idx + 1);
            let can_trade = days_remaining >= self.config.max_days_hold;

            // Advance simulated day (resets daily counters on date change)
            self.advance_sim_day(&day.date);

            // Update equity curve
            self.update_open_positions(&day.date, spot, &hist_vols, day_idx);
            let total_equity = self.total_equity();
            self.equity_curve.add_point(day.date.clone(), total_equity);
            
            // Generate signals based on volatility
            if let Some(&hist_vol) = hist_vols.get(day_idx) {
                // Strategy: Buy ATM calls when vol is below threshold
                if can_trade && hist_vol < volatility_threshold
                    && self.can_open_position()
                    && self.risk_guards_allow_entry() {
                    self.open_call_position(
                        symbol,
                        spot,
                        spot,  // ATM strike
                        self.config.days_to_expiry,
                        hist_vol,
                        &day.date,
                        ExerciseStyle::American,  // Use American options by default
                    );
                }
            }
            
            // Check exit conditions for all open positions
            self.check_exit_conditions(&day.date, spot, &hist_vols, day_idx);
            self.record_equity(&day.date);
        }
        
        // Close all remaining positions at end, using the final observed price —
        // not the first day's price (see TestFiles/DollarBill_RECOMMENDED_CHANGES.md #1).
        let final_day = historical_data.last()
            .expect("non-empty after guard");
        self.close_all_positions(&final_day.date, final_day.close);
        self.record_equity(&final_day.date);
        
        self.generate_result(symbol, start_date, end_date)
    }
    
    /// Run backtest with custom signal generator function
    pub fn run_with_signals<F>(
        &mut self,
        symbol: &str,
        mut historical_data: Vec<HistoricalDay>,
        mut signal_fn: F,
    ) -> BacktestResult
    where
        F: FnMut(&str, f64, usize, &[f64]) -> Vec<SignalAction>,
    {
        if historical_data.is_empty() {
            return self.generate_result(symbol, "N/A".to_string(), "N/A".to_string());
        }
        
        historical_data.sort_by(|a, b| a.date.cmp(&b.date));
        // Safety: the empty-data guard above guarantees at least one element.
        let start_date = historical_data.first()
            .expect("non-empty after guard").date.clone();
        let end_date = historical_data.last()
            .expect("non-empty after guard").date.clone();
        
        let hist_vols = self.calculate_rolling_volatility(&historical_data, 20);
        
        for (day_idx, day) in historical_data.iter().enumerate() {
            let spot = day.close;
            
            // Don't open new positions if we're too close to the end of backtest
            // (not enough remaining data to properly manage the position)
            let days_remaining = historical_data.len().saturating_sub(day_idx + 1);
            let can_trade = days_remaining >= self.config.max_days_hold;

            // Advance simulated day (resets daily counters on date change)
            self.advance_sim_day(&day.date);

            // Update positions and equity
            self.update_open_positions(&day.date, spot, &hist_vols, day_idx);
            let total_equity = self.total_equity();
            self.equity_curve.add_point(day.date.clone(), total_equity);
            
            // Get signals from custom function. Only expose volatility observations
            // up to and including today — never the full series (see
            // TestFiles/DollarBill_RECOMMENDED_CHANGES.md #6: lookahead bias).
            let signals = signal_fn(symbol, spot, day_idx, &hist_vols[..=day_idx]);
            
            // Execute signals
            let current_vol = hist_vols.get(day_idx).copied().unwrap_or(0.25);
            for signal in signals {
                if can_trade && self.can_open_position() && self.risk_guards_allow_entry() {
                    match signal {
                        SignalAction::BuyCall { strike, days_to_expiry, volatility } => {
                            self.open_call_position(symbol, spot, strike, days_to_expiry, volatility, &day.date, ExerciseStyle::European);
                        },
                        SignalAction::BuyPut { strike, days_to_expiry, volatility } => {
                            self.open_put_position(symbol, spot, strike, days_to_expiry, volatility, &day.date, ExerciseStyle::European);
                        },
                        SignalAction::SellCall { strike, days_to_expiry, volatility } => {
                            self.open_short_call_position(symbol, spot, strike, days_to_expiry, volatility, &day.date);
                        },
                        SignalAction::SellPut { strike, days_to_expiry, volatility } => {
                            self.open_short_put_position(symbol, spot, strike, days_to_expiry, volatility, &day.date);
                        },
                        SignalAction::ClosePosition { position_id } => {
                            if let Some(hist_vol) = hist_vols.get(day_idx) {
                                self.close_position_by_id(position_id, &day.date, spot, *hist_vol, 0);
                            }
                        },
                        // Phase 6: Multi-leg spread strategies
                        SignalAction::IronCondor { sell_call_strike, buy_call_strike, sell_put_strike, buy_put_strike, days_to_expiry } => {
                            self.open_iron_condor(symbol, spot, sell_call_strike, buy_call_strike, sell_put_strike, buy_put_strike, days_to_expiry, &day.date, current_vol);
                        },
                        SignalAction::CreditCallSpread { sell_strike, buy_strike, days_to_expiry } => {
                            self.open_credit_call_spread(symbol, spot, sell_strike, buy_strike, days_to_expiry, &day.date, current_vol);
                        },
                        SignalAction::CreditPutSpread { sell_strike, buy_strike, days_to_expiry } => {
                            self.open_credit_put_spread(symbol, spot, sell_strike, buy_strike, days_to_expiry, &day.date, current_vol);
                        },
                        SignalAction::CoveredCall { sell_strike, days_to_expiry } => {
                            self.open_covered_call(symbol, spot, sell_strike, days_to_expiry, &day.date, current_vol);
                        },
                        // Multi-leg strategies via legacy signal variants
                        SignalAction::SellStraddle { strike, days_to_expiry } => {
                            // Sell ATM (or specified) straddle: short call + short put
                            self.open_short_call_position(symbol, spot, strike, days_to_expiry, current_vol, &day.date);
                            self.open_short_put_position(symbol, spot, strike, days_to_expiry, current_vol, &day.date);
                        },
                        SignalAction::BuyStraddle { strike, days_to_expiry } => {
                            // Buy straddle: long call + long put
                            self.open_call_position(symbol, spot, strike, days_to_expiry, current_vol, &day.date, ExerciseStyle::European);
                            self.open_put_position(symbol, spot, strike, days_to_expiry, current_vol, &day.date, ExerciseStyle::European);
                        },
                        SignalAction::IronButterfly { center_strike, wing_width, days_to_expiry } => {
                            // Iron butterfly: sell ATM call + put, buy OTM call + put
                            self.open_iron_condor(
                                symbol, spot,
                                center_strike,                // sell call strike (ATM)
                                center_strike + wing_width,   // buy call strike  (OTM)
                                center_strike,                // sell put strike  (ATM)
                                center_strike - wing_width,   // buy put strike   (OTM)
                                days_to_expiry, &day.date, current_vol,
                            );
                        },
                        SignalAction::LongIronButterfly { center_strike, wing_width, days_to_expiry } => {
                            // Long iron butterfly: buy ATM call + put, sell OTM call + put
                            self.open_call_position(symbol, spot, center_strike, days_to_expiry, current_vol, &day.date, ExerciseStyle::European);
                            self.open_put_position(symbol, spot, center_strike, days_to_expiry, current_vol, &day.date, ExerciseStyle::European);
                            self.open_short_call_position(symbol, spot, center_strike + wing_width, days_to_expiry, current_vol, &day.date);
                            self.open_short_put_position(symbol, spot, center_strike - wing_width, days_to_expiry, current_vol, &day.date);
                        },
                        SignalAction::CashSecuredPut { strike, days_to_expiry } => {
                            // Cash-secured put: sell put at the specified absolute strike
                            self.open_short_put_position(symbol, spot, strike, days_to_expiry, current_vol, &day.date);
                        },
                        SignalAction::NoAction => {
                            // Do nothing
                        },
                    }
                }
            }
            
            // Check exit conditions for all open positions
            self.check_exit_conditions(&day.date, spot, &hist_vols, day_idx);
            self.record_equity(&day.date);
        }
        
        // Close all remaining positions using the final observed price —
        // not the first day's price (see TestFiles/DollarBill_RECOMMENDED_CHANGES.md #1).
        let final_day = historical_data.last()
            .expect("non-empty after guard");
        self.close_all_positions(&final_day.date, final_day.close);
        self.record_equity(&final_day.date);
        
        self.generate_result(symbol, start_date, end_date)
    }
    
    fn open_call_position(
        &mut self,
        symbol: &str,
        spot: f64,
        strike: f64,
        _days_to_expiry: usize,  // Use config instead
        volatility: f64,
        date: &str,
        exercise_style: ExerciseStyle,
    ) {
        let time_to_expiry = self.config.days_to_expiry as f64 / 365.0;
        
        // Choose pricing model based on exercise style
        let (price, greeks) = match exercise_style {
            ExerciseStyle::European => {
                let greeks = black_scholes_merton_call(
                    spot,
                    strike,
                    time_to_expiry,
                    self.config.risk_free_rate,
                    volatility,
                    0.0,
                );
                (greeks.price, greeks)
            },
            ExerciseStyle::American => {
                let config = BinomialConfig {
                    use_dividends: self.config.dividend_yield > 0.0,
                    dividend_yield: self.config.dividend_yield,
                    ..BinomialConfig::default()
                };
                let price = american_call_binomial(spot, strike, time_to_expiry, self.config.risk_free_rate, volatility, &config);
                let greeks = crate::models::american::american_call_greeks(spot, strike, time_to_expiry, self.config.risk_free_rate, volatility, &config);
                (price, greeks)
            }
        };
        
        // Calculate position size first
        let position_size = self.calculate_position_size_with_vol(price, volatility);
        if position_size == 0 {
            return;
        }
        // Partial-fill model: in panic regimes only a fraction of the order executes.
        let position_size = self.config.trading_costs.apply_partial_fill(position_size, volatility);
        if position_size == 0 {
            return;
        }
        
        // Check portfolio risk limits if enabled
        if !self.can_open_position_with_portfolio_check(symbol, price, volatility, position_size) {
            return;
        }
        
        let mut position = Position::new(
            self.position_counter,
            symbol.to_string(),
            OptionType::Call,
            exercise_style,
            strike,
            position_size,
            price,
            date.to_string(),
            spot,
            Some(greeks),
        );
        position.expiry_date = Self::compute_expiry_date(date, time_to_expiry);
        
        // Effective fill price when buying (we pay more than mid due to spread)
        let effective_price = self.effective_price_ctx(price, true, volatility, position_size);
        let commission = self.calculate_commission(position_size);
        let slippage = self.config.trading_costs.one_way_slippage(price, position_size, volatility);
        
        let mut trade = Trade::new(
            self.position_counter,
            TradeType::Entry,
            date.to_string(),
            symbol.to_string(),
            effective_price,
            position_size,
            spot,
            Some(greeks),
            commission,
        );
        trade.mid_price = price;
        trade.slippage = slippage;
        
        let cost = trade.total_cost();
        self.current_capital -= cost;
        self.ledger.debit(cost, trade.commission);
        self.positions.push(position);
        self.trades.push(trade);
        self.position_counter += 1;
        self.daily_trades_taken += 1;
    }
    
    fn open_put_position(
        &mut self,
        symbol: &str,
        spot: f64,
        strike: f64,
        _days_to_expiry: usize,  // Use config instead
        volatility: f64,
        date: &str,
        exercise_style: ExerciseStyle,
    ) {
        let time_to_expiry = self.config.days_to_expiry as f64 / 365.0;
        
        // Choose pricing model based on exercise style
        let (price, greeks) = match exercise_style {
            ExerciseStyle::European => {
                let greeks = black_scholes_merton_put(
                    spot,
                    strike,
                    time_to_expiry,
                    self.config.risk_free_rate,
                    volatility,
                    0.0,
                );
                (greeks.price, greeks)
            },
            ExerciseStyle::American => {
                let config = BinomialConfig {
                    use_dividends: self.config.dividend_yield > 0.0,
                    dividend_yield: self.config.dividend_yield,
                    ..BinomialConfig::default()
                };
                let price = american_put_binomial(spot, strike, time_to_expiry, self.config.risk_free_rate, volatility, &config);
                let greeks = crate::models::american::american_put_greeks(spot, strike, time_to_expiry, self.config.risk_free_rate, volatility, &config);
                (price, greeks)
            }
        };
        
        // Calculate position size first
        let position_size = self.calculate_position_size_with_vol(price, volatility);
        if position_size == 0 {
            return;
        }
        // Partial-fill model: in panic regimes only a fraction of the order executes.
        let position_size = self.config.trading_costs.apply_partial_fill(position_size, volatility);
        if position_size == 0 {
            return;
        }
        
        // Check portfolio risk limits if enabled
        if !self.can_open_position_with_portfolio_check(symbol, price, volatility, position_size) {
            return;
        }
        
        let mut position = Position::new(
            self.position_counter,
            symbol.to_string(),
            OptionType::Put,
            exercise_style,
            strike,
            position_size,
            price,
            date.to_string(),
            spot,
            Some(greeks),
        );
        position.expiry_date = Self::compute_expiry_date(date, time_to_expiry);
        
        // Effective fill price when buying (we pay more than mid due to spread)
        let effective_price = self.effective_price_ctx(price, true, volatility, position_size);
        let commission = self.calculate_commission(position_size);
        let slippage = self.config.trading_costs.one_way_slippage(price, position_size, volatility);
        
        let mut trade = Trade::new(
            self.position_counter,
            TradeType::Entry,
            date.to_string(),
            symbol.to_string(),
            effective_price,
            position_size,
            spot,
            Some(greeks),
            commission,
        );
        trade.mid_price = price;
        trade.slippage = slippage;
        
        let cost = trade.total_cost();
        self.current_capital -= cost;
        self.ledger.debit(cost, trade.commission);
        self.positions.push(position);
        self.trades.push(trade);
        self.position_counter += 1;
        self.daily_trades_taken += 1;
    }
    
    fn open_short_call_position(
        &mut self,
        symbol: &str,
        spot: f64,
        strike: f64,
        _days_to_expiry: usize,  // Use config instead
        volatility: f64,
        date: &str,
    ) {
        let time_to_expiry = self.config.days_to_expiry as f64 / 365.0;
        let greeks = black_scholes_merton_call(
            spot,
            strike,
            time_to_expiry,
            self.config.risk_free_rate,
            volatility,
            0.0,
        );
        
        // Calculate position size first
        let position_size = self.calculate_position_size_with_vol(greeks.price, volatility);
        if position_size == 0 {
            return;
        }
        // Partial-fill model: in panic regimes only a fraction of the order executes.
        let position_size = self.config.trading_costs.apply_partial_fill(position_size, volatility);
        if position_size == 0 {
            return;
        }
        
        // Check portfolio risk limits if enabled
        if !self.can_open_position_with_portfolio_check(symbol, greeks.price, volatility, position_size) {
            return;
        }

        // Reg T margin check: do we have enough capital to hold this naked short call?
        let margin = naked_call_margin(spot, strike, greeks.price);
        if !has_sufficient_margin(&margin, position_size, self.current_capital) {
            return;
        }

        // For short positions, quantity is negative
        let mut position = Position::new(
            self.position_counter,
            symbol.to_string(),
            OptionType::Call,
            ExerciseStyle::European,
            strike,
            -position_size,  // Negative for short
            greeks.price,
            date.to_string(),
            spot,
            Some(greeks),
        );
        position.expiry_date = Self::compute_expiry_date(date, time_to_expiry);
        
        // Effective fill price when selling (we get less than mid due to spread)
        let effective_price = self.effective_price_ctx(greeks.price, false, volatility, position_size);
        let commission = self.calculate_commission(position_size);
        let slippage = self.config.trading_costs.one_way_slippage(greeks.price, position_size, volatility);
        
        let mut trade = Trade::new(
            self.position_counter,
            TradeType::Entry,
            date.to_string(),
            symbol.to_string(),
            effective_price,
            -position_size,  // Negative for short
            spot,
            Some(greeks),
            commission,
        );
        trade.mid_price = greeks.price;
        trade.slippage = slippage;
        
        // For short options: credit received = effective_price × qty × 100 − commission
        let proceeds = trade.proceeds();
        self.current_capital += proceeds;
        self.ledger.credit(proceeds, trade.commission, 0.0);
        self.positions.push(position);
        self.trades.push(trade);
        self.position_counter += 1;
        self.daily_trades_taken += 1;
    }
    
    fn open_short_put_position(
        &mut self,
        symbol: &str,
        spot: f64,
        strike: f64,
        _days_to_expiry: usize,  // Use config instead
        volatility: f64,
        date: &str,
    ) {
        let time_to_expiry = self.config.days_to_expiry as f64 / 365.0;
        let greeks = black_scholes_merton_put(
            spot,
            strike,
            time_to_expiry,
            self.config.risk_free_rate,
            volatility,
            0.0,
        );
        
        // Calculate position size first
        let position_size = self.calculate_position_size_with_vol(greeks.price, volatility);
        if position_size == 0 {
            return;
        }
        
        // Partial-fill model: in panic regimes only a fraction of the order executes.
        let position_size = self.config.trading_costs.apply_partial_fill(position_size, volatility);
        if position_size == 0 {
            return;
        }
        
        // Check portfolio risk limits if enabled
        if !self.can_open_position_with_portfolio_check(symbol, greeks.price, volatility, position_size) {
            return;
        }

        // Reg T margin check: do we have enough capital to hold this naked short put?
        let margin = naked_put_margin(spot, strike, greeks.price);
        if !has_sufficient_margin(&margin, position_size, self.current_capital) {
            return;
        }

        // For short positions, quantity is negative
        let mut position = Position::new(
            self.position_counter,
            symbol.to_string(),
            OptionType::Put,
            ExerciseStyle::European,
            strike,
            -position_size,  // Negative for short
            greeks.price,
            date.to_string(),
            spot,
            Some(greeks),
        );
        position.expiry_date = Self::compute_expiry_date(date, time_to_expiry);
        
        // Effective fill price when selling (we get less than mid due to spread)
        let effective_price = self.effective_price_ctx(greeks.price, false, volatility, position_size);
        let commission = self.calculate_commission(position_size);
        let slippage = self.config.trading_costs.one_way_slippage(greeks.price, position_size, volatility);
        
        let mut trade = Trade::new(
            self.position_counter,
            TradeType::Entry,
            date.to_string(),
            symbol.to_string(),
            effective_price,
            -position_size,  // Negative for short
            spot,
            Some(greeks),
            commission,
        );
        trade.mid_price = greeks.price;
        trade.slippage = slippage;
        
        // For short puts: credit received = effective_price × qty × 100 − commission
        let proceeds = trade.proceeds();
        self.current_capital += proceeds;
        self.ledger.credit(proceeds, trade.commission, 0.0);
        self.positions.push(position);
        self.trades.push(trade);
        self.position_counter += 1;
        self.daily_trades_taken += 1;
    }
    
    // Phase 6: Multi-leg spread position methods
    
    /// Open an iron condor (4-leg spread)
    /// Sells OTM call and OTM put, buys further OTM call and put for protection
    fn open_iron_condor(
        &mut self,
        symbol: &str,
        spot: f64,
        sell_call_strike: f64,
        buy_call_strike: f64,
        sell_put_strike: f64,
        buy_put_strike: f64,
        days_to_expiry: usize,
        date: &str,
        volatility: f64,
    ) {
        let time_to_expiry = days_to_expiry as f64 / 365.0;
        
        // Calculate prices for all legs
        let sell_call_price = black_scholes_merton_call(spot, sell_call_strike, time_to_expiry, self.config.risk_free_rate, volatility, 0.0).price;
        let buy_call_price = black_scholes_merton_call(spot, buy_call_strike, time_to_expiry, self.config.risk_free_rate, volatility, 0.0).price;
        let sell_put_price = black_scholes_merton_put(spot, sell_put_strike, time_to_expiry, self.config.risk_free_rate, volatility, 0.0).price;
        let buy_put_price = black_scholes_merton_put(spot, buy_put_strike, time_to_expiry, self.config.risk_free_rate, volatility, 0.0).price;
        
        // Net premium received (positive for credit)
        let net_premium = sell_call_price + sell_put_price - buy_call_price - buy_put_price;
        
        // Max loss is the wider wing minus premium, not the distance between the
        // short strikes (see TestFiles/DollarBill_RECOMMENDED_CHANGES.md #2).
        let call_width = (buy_call_strike - sell_call_strike).abs();
        let put_width = (sell_put_strike - buy_put_strike).abs();
        let max_loss = call_width.max(put_width) - net_premium;
        let position_size = self.calculate_position_size_for_spread(max_loss.abs());
        
        if position_size == 0 {
            return;
        }
        
        // Open all four legs
        self.open_spread_leg(symbol, spot, sell_call_strike, -(position_size as i32), OptionType::Call, sell_call_price, date, time_to_expiry, volatility);
        self.open_spread_leg(symbol, spot, buy_call_strike, position_size as i32, OptionType::Call, buy_call_price, date, time_to_expiry, volatility);
        self.open_spread_leg(symbol, spot, sell_put_strike, -(position_size as i32), OptionType::Put, sell_put_price, date, time_to_expiry, volatility);
        self.open_spread_leg(symbol, spot, buy_put_strike, position_size as i32, OptionType::Put, buy_put_price, date, time_to_expiry, volatility);
    }
    
    /// Open a credit call spread (bullish)
    /// Sells ITM/ATM call, buys OTM call
    fn open_credit_call_spread(
        &mut self,
        symbol: &str,
        spot: f64,
        sell_strike: f64,
        buy_strike: f64,
        days_to_expiry: usize,
        date: &str,
        volatility: f64,
    ) {
        let time_to_expiry = days_to_expiry as f64 / 365.0;
        
        let sell_price = black_scholes_merton_call(spot, sell_strike, time_to_expiry, self.config.risk_free_rate, volatility, 0.0).price;
        let buy_price = black_scholes_merton_call(spot, buy_strike, time_to_expiry, self.config.risk_free_rate, volatility, 0.0).price;
        let net_premium = sell_price - buy_price;
        
        // Max loss is spread width minus premium
        let max_loss = (buy_strike - sell_strike) - net_premium;
        let position_size = self.calculate_position_size_for_spread(max_loss.abs());
        
        if position_size == 0 {
            return;
        }
        
        self.open_spread_leg(symbol, spot, sell_strike, -(position_size as i32), OptionType::Call, sell_price, date, time_to_expiry, volatility);
        self.open_spread_leg(symbol, spot, buy_strike, position_size as i32, OptionType::Call, buy_price, date, time_to_expiry, volatility);
    }
    
    /// Open a credit put spread (bearish)
    /// Sells ITM/ATM put, buys OTM put
    fn open_credit_put_spread(
        &mut self,
        symbol: &str,
        spot: f64,
        sell_strike: f64,
        buy_strike: f64,
        days_to_expiry: usize,
        date: &str,
        volatility: f64,
    ) {
        let time_to_expiry = days_to_expiry as f64 / 365.0;
        
        let sell_price = black_scholes_merton_put(spot, sell_strike, time_to_expiry, self.config.risk_free_rate, volatility, 0.0).price;
        let buy_price = black_scholes_merton_put(spot, buy_strike, time_to_expiry, self.config.risk_free_rate, volatility, 0.0).price;
        let net_premium = sell_price - buy_price;
        
        // Max loss is spread width minus premium
        let max_loss = (sell_strike - buy_strike) - net_premium;
        let position_size = self.calculate_position_size_for_spread(max_loss.abs());
        
        if position_size == 0 {
            return;
        }
        
        self.open_spread_leg(symbol, spot, sell_strike, -(position_size as i32), OptionType::Put, sell_price, date, time_to_expiry, volatility);
        self.open_spread_leg(symbol, spot, buy_strike, position_size as i32, OptionType::Put, buy_price, date, time_to_expiry, volatility);
    }
    
    /// Open a covered call
    /// Buy stock, sell call against it
    fn open_covered_call(
        &mut self,
        symbol: &str,
        spot: f64,
        sell_strike: f64,
        days_to_expiry: usize,
        date: &str,
        volatility: f64,
    ) {
        let time_to_expiry = days_to_expiry as f64 / 365.0;
        
        // Buy 100 shares of stock
        let shares_to_buy = 100;
        let stock_cost = spot * shares_to_buy as f64;
        
        // Sell call
        let call_price = black_scholes_merton_call(spot, sell_strike, time_to_expiry, self.config.risk_free_rate, volatility, 0.0).price;
        let call_premium = call_price * shares_to_buy as f64;
        
        // Net debit = stock cost - call premium
        let net_debit = stock_cost - call_premium;
        
        // Check if we have enough capital
        if net_debit > self.current_capital {
            return;
        }
        
        // Open stock position (long)
        self.open_stock_position(symbol, shares_to_buy, spot, date);
        
        // Open short call position
        self.open_spread_leg(symbol, spot, sell_strike, -shares_to_buy, OptionType::Call, call_price, date, time_to_expiry, volatility);
    }
    
    /// Helper method to open individual spread legs
    fn open_spread_leg(
        &mut self,
        symbol: &str,
        spot: f64,
        strike: f64,
        quantity: i32,
        option_type: OptionType,
        price: f64,
        date: &str,
        time_to_expiry: f64,
        volatility: f64,
    ) {
        let greeks = match option_type {
            OptionType::Call => black_scholes_merton_call(spot, strike, time_to_expiry, self.config.risk_free_rate, volatility, 0.0),
            OptionType::Put => black_scholes_merton_put(spot, strike, time_to_expiry, self.config.risk_free_rate, volatility, 0.0),
        };
        
        let mut position = Position::new(
            self.position_counter,
            symbol.to_string(),
            option_type,
            ExerciseStyle::European,
            strike,
            quantity,
            price,
            date.to_string(),
            spot,
            Some(greeks),
        );
        position.expiry_date = Self::compute_expiry_date(date, time_to_expiry);
        
        let effective_price = self.effective_price_ctx(price, quantity > 0, volatility, quantity.abs());
        let commission = self.calculate_commission(quantity.abs());
        let slippage = self.config.trading_costs.one_way_slippage(price, quantity.abs(), volatility);
        
        let mut trade = Trade::new(
            self.position_counter,
            TradeType::Entry,
            date.to_string(),
            symbol.to_string(),
            effective_price,
            quantity,
            spot,
            Some(greeks),
            commission,
        );
        trade.mid_price = price;
        trade.slippage = slippage;
        
        // Long legs are debits (we pay), short legs are credits (we receive)
        if quantity > 0 {
            let cost = trade.total_cost();
            self.current_capital -= cost;
            self.ledger.debit(cost, trade.commission);
        } else {
            let proceeds = trade.proceeds();
            self.current_capital += proceeds;
            self.ledger.credit(proceeds, trade.commission, 0.0);
        }
        self.positions.push(position);
        self.trades.push(trade);
        self.position_counter += 1;
        self.daily_trades_taken += 1;
    }
    
    /// Open a stock position (for covered calls)
    fn open_stock_position(&mut self, symbol: &str, shares: i32, price: f64, date: &str) {
        // Create a synthetic stock position (using a call with strike=0 as proxy)
        let position = Position::new(
            self.position_counter,
            symbol.to_string(),
            OptionType::Call, // Using Call as proxy for stock
            ExerciseStyle::European,
            0.0, // Strike = 0 for stock
            shares,
            price,
            date.to_string(),
            price,
            None, // No Greeks for stock
        );
        
        let commission = self.calculate_commission(shares.abs());
        
        let trade = Trade::new(
            self.position_counter,
            TradeType::Entry,
            date.to_string(),
            symbol.to_string(),
            price,
            shares,
            price,
            None,
            commission,
        );
        
        let cost = trade.total_cost();
        self.current_capital -= cost;
        self.ledger.debit(cost, trade.commission);
        self.positions.push(position);
        self.trades.push(trade);
        self.position_counter += 1;
        self.daily_trades_taken += 1;
    }
    
    /// Calculate position size for spreads based on max loss
    fn calculate_position_size_for_spread(&self, max_loss_per_share: f64) -> usize {
        let max_loss_per_contract = max_loss_per_share * 100.0; // Options are for 100 shares
        let max_risk_per_position = self.current_capital * 0.02; // 2% of capital max risk
        
        if max_loss_per_contract <= 0.0 {
            return 1; // Minimum 1 contract
        }
        
        let max_contracts = (max_risk_per_position / max_loss_per_contract) as usize;
        max_contracts.clamp(1, 10) // Between 1 and 10 contracts
    }
    
    fn update_open_positions(&mut self, date: &str, spot: f64, hist_vols: &[f64], day_idx: usize) {
        if let Some(&volatility) = hist_vols.get(day_idx) {
            // Calculate days held for all positions first (avoid borrow conflict)
            let positions_data: Vec<_> = self.positions.iter()
                .filter(|p| matches!(p.status, PositionStatus::Open))
                .map(|p| (p.id, p.entry_date.clone(), p.strike, matches!(p.option_type, OptionType::Call)))
                .collect();
            
            for (pos_id, entry_date, strike, is_call) in positions_data {
                let days_held = self.calculate_days_between(&entry_date, date);
                let days_to_expiry = self.config.days_to_expiry.saturating_sub(days_held).max(1);
                let time_to_expiry = days_to_expiry as f64 / 365.0;
                
                // Price the option at current spot and vol
                let current_price = if is_call {
                    black_scholes_merton_call(
                        spot,
                        strike,
                        time_to_expiry,
                        self.config.risk_free_rate,
                        volatility,
                        0.0,
                    ).price
                } else {
                    black_scholes_merton_put(
                        spot,
                        strike,
                        time_to_expiry,
                        self.config.risk_free_rate,
                        volatility,
                        0.0,
                    ).price
                };
                
                // Update the position
                if let Some(position) = self.positions.iter_mut().find(|p| p.id == pos_id) {
                    position.update_unrealized_pnl(current_price);
                }
            }
        }
    }
    
    fn check_exit_conditions(&mut self, date: &str, spot: f64, hist_vols: &[f64], day_idx: usize) {
        let volatility = hist_vols.get(day_idx).copied().unwrap_or(0.25);  // Default vol if missing

        // Short positions are managed by the shared risk::position_management
        // layer (identical decision logic to the live bot) — see
        // TestFiles/DollarBill_RECOMMENDED_CHANGES.md #5.
        self.manage_short_positions_shared(date, spot, hist_vols, day_idx);

        let mut positions_to_close = Vec::new();
        
        for position in self.positions.iter() {
            if !matches!(position.status, PositionStatus::Open) {
                continue;
            }
            // Short positions were already evaluated above.
            if position.quantity < 0 {
                continue;
            }
            
            let days_held = self.calculate_days_between(&position.entry_date, date);
            
            // Time-based exit: Close after max_days_hold or at expiry
            if days_held >= self.config.max_days_hold {
                positions_to_close.push((position.id, days_held, "Max Hold Period".to_string()));
                continue;
            }
            
            // Also close if approaching expiry (within 2 days)
            if days_held >= self.config.days_to_expiry.saturating_sub(2) {
                positions_to_close.push((position.id, days_held, "Near Expiry".to_string()));
                continue;
            }

            // Stop loss (long positions)
            if let Some(stop_pct) = self.config.stop_loss_pct {
                let loss_pct = (position.unrealized_pnl / (position.entry_price * position.quantity.abs() as f64 * 100.0)) * 100.0;
                if loss_pct < -stop_pct {
                    positions_to_close.push((position.id, days_held, "Stop Loss".to_string()));
                    continue;
                }
            }
            
            // Take profit
            if let Some(profit_pct) = self.config.take_profit_pct {
                let profit_pct_realized = (position.unrealized_pnl / (position.entry_price * position.quantity.abs() as f64 * 100.0)) * 100.0;
                if profit_pct_realized > profit_pct {
                    positions_to_close.push((position.id, days_held, "Take Profit".to_string()));
                }
            }
        }
        
        // Execute closes
        for (position_id, days_held, _reason) in positions_to_close {
            self.close_position_by_id(position_id, date, spot, volatility, days_held);
        }
    }
    
    fn close_position_by_id(&mut self, position_id: usize, date: &str, spot: f64, volatility: f64, days_held: usize) {
        // ── Phase 1: mutate the position and extract what we need ────────────────
        // The mutable borrow of `self.positions` (via iter_mut) must end before
        // we can call `self.effective_price_ctx` / `self.calculate_commission`,
        // which borrow all of `self`.  Rust's field-projection rules allow
        // reading `self.config.*` alongside a mutable borrow of `self.positions`,
        // but NOT a full `&self` method call at the same time.
        struct CloseInfo {
            exit_price:  f64,
            entry_price: f64,
            quantity:    i32,
            entry_qty:   u32,
            symbol:      String,
        }

        let info: Option<CloseInfo> = {
            let pos = self.positions.iter_mut().find(|p| p.id == position_id);
            if let Some(position) = pos {
                if !matches!(position.status, PositionStatus::Open) {
                    None
                } else {
                    let days_to_expiry = self.config.days_to_expiry.saturating_sub(days_held).max(1);
                    let time_to_expiry = days_to_expiry as f64 / 365.0;
                    let risk_free_rate = self.config.risk_free_rate;

                    let exit_price = match (&position.option_type, &position.exercise_style) {
                        (OptionType::Call, ExerciseStyle::European) => {
                            black_scholes_merton_call(spot, position.strike, time_to_expiry, risk_free_rate, volatility, 0.0).price
                        },
                        (OptionType::Call, ExerciseStyle::American) => {
                            let config = BinomialConfig::default();
                            american_call_binomial(spot, position.strike, time_to_expiry, risk_free_rate, volatility, &config)
                        },
                        (OptionType::Put, ExerciseStyle::European) => {
                            black_scholes_merton_put(spot, position.strike, time_to_expiry, risk_free_rate, volatility, 0.0).price
                        },
                        (OptionType::Put, ExerciseStyle::American) => {
                            let config = BinomialConfig::default();
                            american_put_binomial(spot, position.strike, time_to_expiry, risk_free_rate, volatility, &config)
                        },
                    };

                    let entry_price = position.entry_price;
                    let quantity    = position.quantity;
                    let entry_qty   = quantity.unsigned_abs();
                    let symbol      = position.symbol.clone();

                    position.close(exit_price, date.to_string(), spot, days_held);

                    Some(CloseInfo { exit_price, entry_price, quantity, entry_qty, symbol })
                }
            } else {
                None
            }
        }; // ← mutable borrow of self.positions dropped here

        let info = match info { Some(i) => i, None => return };
        let CloseInfo { exit_price, entry_price, quantity, entry_qty, symbol } = info;

        // ── Phase 2: post-close accounting (no mutable borrow conflict) ──────────
        let is_selling = quantity > 0;
        let abs_qty    = quantity.unsigned_abs() as i32;

        let effective_exit_price = self.effective_price_ctx(exit_price, !is_selling, volatility, abs_qty);
        let commission           = self.calculate_commission(quantity);
        let slippage             = (effective_exit_price - exit_price).abs();

        let mut trade = Trade::new(
            position_id,
            TradeType::Exit,
            date.to_string(),
            symbol,
            effective_exit_price,
            quantity,
            spot,
            None,
            commission,
        );
        trade.mid_price = exit_price;
        trade.slippage  = slippage;

        // Calculate P&L:
        // Long exit  (selling to close): receive proceeds − commission
        // Short exit (buying to cover):  pay fill price + commission
        if quantity > 0 {
            let proceeds = trade.proceeds();
            let realized = proceeds - entry_price * entry_qty as f64 * 100.0;
            self.current_capital += proceeds;
            self.ledger.credit(proceeds, trade.commission, realized);
        } else {
            let cost     = trade.total_cost();
            let realized = entry_price * entry_qty as f64 * 100.0 - cost;
            self.current_capital -= cost;
            self.ledger.debit(cost, trade.commission);
            if realized != 0.0 {
                self.ledger.credit(0.0, 0.0, realized);
            }
        }
        self.trades.push(trade);
    }
    
    fn close_all_positions(&mut self, date: &str, spot: f64) {
        let positions_to_close: Vec<_> = self.positions.iter()
            .enumerate()
            .filter(|(_, p)| matches!(p.status, PositionStatus::Open))
            .map(|(idx, p)| {
                let is_call = matches!(p.option_type, OptionType::Call);
                (idx, p.id, p.symbol.clone(), p.entry_date.clone(), p.entry_price, is_call, p.strike, p.quantity)
            })
            .collect();

        for (idx, pos_id, symbol, entry_date, entry_price, is_call, strike, quantity) in positions_to_close {
            let days_held = self.calculate_days_between(&entry_date, date);

            // Expiry value: intrinsic only (time value = 0 at expiry)
            let intrinsic = if is_call {
                (spot - strike).max(0.0)
            } else {
                (strike - spot).max(0.0)
            };

            if intrinsic > 0.0 {
                // ITM exercise (long) or assignment (short)
                let commission = self.calculate_commission(quantity.unsigned_abs() as i32);
                self.positions[idx].close(intrinsic, date.to_string(), spot, days_held);

                // Gross settlement: positive for longs (receive intrinsic), negative for shorts (pay)
                let gross = intrinsic * quantity as f64 * 100.0;
                let net   = gross - commission;
                self.current_capital += net;

                // Record the closing trade so P&L analytics include expiry settlements
                let trade = Trade::new(
                    pos_id,
                    TradeType::Exit,
                    date.to_string(),
                    symbol,
                    intrinsic,
                    quantity,
                    spot,
                    None,
                    commission,
                );
                self.trades.push(trade);

                // Ledger accounting
                let entry_qty = quantity.unsigned_abs() as f64;
                let realized  = gross - entry_price * entry_qty * 100.0 - commission;
                if gross >= 0.0 {
                    // Long exercise: credit net proceeds
                    self.ledger.credit(net, commission, realized);
                } else {
                    // Short assignment: debit gross + commission
                    self.ledger.debit(gross.abs() + commission, commission);
                    if realized != 0.0 {
                        self.ledger.credit(0.0, 0.0, realized);
                    }
                }
            } else {
                // OTM: expires worthless — no commission charged (standard brokerage practice)
                // Long: lose full premium (already deducted at entry)
                // Short: keep full premium (already credited at entry)
                self.positions[idx].expire(date.to_string(), spot, days_held);
            }
        }
    }
    
    fn can_open_position(&self) -> bool {
        let open_positions = self.positions.iter()
            .filter(|p| matches!(p.status, PositionStatus::Open))
            .count();
        
        if open_positions >= self.config.max_positions {
            return false;
        }
        
        if self.current_capital <= 0.0 {
            return false;
        }
        
        // No additional portfolio risk checks if portfolio management disabled
        true
    }
    
    fn can_open_position_with_portfolio_check(
        &self,
        symbol: &str,
        option_price: f64,
        volatility: f64,
        contracts: i32,
    ) -> bool {
        if !self.can_open_position() {
            return false;
        }

        // ── Buying-power / notional cap (mirrors live bot's order_cost > buying_power check) ──
        if let Some(max_pct) = self.config.max_position_notional_pct {
            let total_equity = self.total_equity();
            let order_notional = option_price * contracts.abs() as f64 * 100.0;
            let allowed_notional = total_equity * max_pct;
            if order_notional > allowed_notional {
                return false;
            }
        }

        // If portfolio management enabled, check risk limits
        if let Some(ref manager) = self.portfolio_manager {
            let decision = manager.can_take_position(symbol, option_price, volatility, contracts);
            decision.can_trade
        } else {
            true
        }
    }
    
    fn calculate_position_size_with_vol(&self, option_price: f64, volatility: f64) -> i32 {
        if let Some(ref manager) = self.portfolio_manager {
            // Use portfolio manager for intelligent sizing
            manager.calculate_position_size(
                option_price,
                volatility,
                None,  // win_rate - could be calculated from historical trades
                None,  // avg_win
                None,  // avg_loss
            )
        } else {
            // Fallback to simple percentage-based sizing
            let available_capital = self.current_capital * (self.config.position_size_pct / 100.0);
            let contracts = (available_capital / (option_price * 100.0)).floor() as i32;
            contracts.clamp(0, 10)  // Limit to 10 contracts max per position
        }
    }
    
    /// Cash already includes entry premiums. Add signed current position value,
    /// including the cost basis, rather than adding only the change in value.
    fn total_equity(&self) -> f64 {
        self.current_capital + self.positions.iter()
            .filter(|p| matches!(p.status, PositionStatus::Open))
            .map(|p| p.entry_price * p.quantity as f64 * 100.0 + p.unrealized_pnl)
            .sum::<f64>()
    }

    fn record_equity(&mut self, date: &str) {
        if self.equity_curve.dates.last().map(String::as_str) == Some(date) {
            self.equity_curve.dates.pop();
            self.equity_curve.equity.pop();
            self.equity_curve.drawdown.pop();
        }
        self.equity_curve.add_point(date.to_string(), self.total_equity());
    }
    
    fn calculate_rolling_volatility(&self, data: &[HistoricalDay], window: usize) -> Vec<f64> {
        let mut vols = Vec::new();
        
        for i in 0..data.len() {
            let end = i + 1;
            let start = end.saturating_sub(window);
            
            if end - start < 2 {
                vols.push(0.25);  // Default
                continue;
            }
            
            let window_data = &data[start..end];
            let mut returns = Vec::new();
            
            for j in 1..window_data.len() {
                let ret = (window_data[j].close / window_data[j-1].close).ln();
                returns.push(ret);
            }
            
            if returns.is_empty() {
                vols.push(0.25);
                continue;
            }
            
            let mean = returns.iter().sum::<f64>() / returns.len() as f64;
            let variance = returns.iter()
                .map(|r| (r - mean).powi(2))
                .sum::<f64>() / returns.len() as f64;
            
            let annual_vol = variance.sqrt() * (252.0_f64).sqrt();
            vols.push(annual_vol.max(0.10).min(2.0));  // Clamp between 10% and 200%
        }
        
        vols
    }
    
    fn calculate_days_between(&self, start: &str, end: &str) -> usize {
        use chrono::NaiveDate;
        
        // Parse dates - Yahoo Finance format: "2025-01-03 00:00:00-05:00"
        let parse_date = |s: &str| -> Option<NaiveDate> {
            // Extract just the date part (YYYY-MM-DD)
            let date_str = s.split_whitespace().next()?;
            NaiveDate::parse_from_str(date_str, "%Y-%m-%d").ok()
        };
        
        match (parse_date(start), parse_date(end)) {
            (Some(start_dt), Some(end_dt)) => {
                (end_dt - start_dt).num_days().unsigned_abs() as usize
            },
            _ => 1  // Fallback
        }
    }

    /// Compute an expiration date string ("YYYY-MM-DD") from an entry date and
    /// a time-to-expiry in years, so positions can be routed through the
    /// shared `risk::position_management` layer (needs a real expiry, not
    /// just a days-to-expiry count).
    fn compute_expiry_date(entry_date: &str, time_to_expiry_years: f64) -> Option<String> {
        use chrono::NaiveDate;
        let date_str = entry_date.split_whitespace().next()?;
        let start = NaiveDate::parse_from_str(date_str, "%Y-%m-%d").ok()?;
        let days = (time_to_expiry_years * 365.0).round() as i64;
        Some((start + chrono::Duration::days(days)).format("%Y-%m-%d").to_string())
    }

    /// Build a `ManagedPosition` snapshot for the shared position-management
    /// layer from an open short option `Position`. Returns `None` when the
    /// position has no known expiry (can't be routed through the shared layer).
    fn build_managed_position(pos: &Position, spot: f64, sigma: f64) -> Option<ManagedPosition> {
        let expiry = pos.expiry_date.as_deref()?;
        let mut parts = expiry.split('-');
        let yy: u32 = parts.next()?.parse::<u32>().ok()? % 100;
        let mm: u32 = parts.next()?.parse().ok()?;
        let dd: u32 = parts.next()?.parse().ok()?;
        let is_call = matches!(pos.option_type, OptionType::Call);
        let occ = AlpacaClient::occ_symbol(&pos.symbol, yy, mm, dd, is_call, pos.strike);

        Some(ManagedPosition {
            symbol: pos.symbol.clone(),
            occ_symbol: Some(occ),
            qty: pos.quantity as f64,
            entry_premium: Some(pos.entry_price),
            expires_at: pos.expiry_date.clone(),
            entry_date: pos.entry_date.clone(),
            roll_count: 0,
            current_mark: spot, // not consumed by manage_open_positions' decision path
            spot,
            sigma,
        })
    }

    /// Evaluate and close short option positions through the SAME shared
    /// `manage_open_positions` layer the live bot uses (see
    /// TestFiles/DollarBill_RECOMMENDED_CHANGES.md #5). Roll/ITM-proximity and
    /// credit-target thresholds are disabled here (no equivalents previously
    /// existed in backtesting config) so this is a minimal, behavior-preserving
    /// swap of the duplicate stop/profit/max-hold logic for the real one.
    fn manage_short_positions_shared(&mut self, date: &str, spot: f64, hist_vols: &[f64], day_idx: usize) {
        let sigma = hist_vols.get(day_idx).copied().unwrap_or(0.25);

        let snapshots: Vec<(usize, ManagedPosition)> = self.positions.iter()
            .filter(|p| matches!(p.status, PositionStatus::Open) && p.quantity < 0)
            .filter_map(|p| Self::build_managed_position(p, spot, sigma).map(|m| (p.id, m)))
            .collect();
        if snapshots.is_empty() {
            return;
        }

        let config = ManagementConfig {
            credit_target_pct: 0.0,
            roll_before_dte: 0,
            max_rolls: 0,
            roll_dte_days: 0,
            risk_free_rate: self.config.risk_free_rate,
            profit_target_pct: self.config.short_take_profit_pct.map(|p| p / 100.0).unwrap_or(0.0),
            stop_loss_pct: self.config.short_stop_loss_pct.map(|p| 1.0 + p / 100.0).unwrap_or(f64::INFINITY),
            max_position_days: self.config.max_days_hold as i64,
            itm_proximity_pct: 0.0,
            roll_trigger_pct: 0.0,
            block_long_premium: false,
            max_portfolio_delta_pct: 0.0,
            protected_equity: Default::default(),
            max_risk_per_symbol_pct: 0.0,
            // The backtester manages single short legs only; structure rules don't apply.
            structure_profit_pct: 0.5,
            structure_stop_pct: 0.5,
            // Weekdays only: backtests have no holiday data.
            calendar: Default::default(),
        };

        let managed: Vec<ManagedPosition> = snapshots.iter().map(|(_, m)| m.clone()).collect();
        // Pass the SIMULATED date, not wall-clock time — PositionMonitor's DTE/roll
        // math must be evaluated against the backtest's "today", not real time.
        let today = date.split_whitespace().next()
            .and_then(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
            .unwrap_or_else(|| chrono::Utc::now().date_naive());
        let actions = manage_open_positions(&managed, &config, 0.0, today);

        for ((pos_id, _), action) in snapshots.iter().zip(actions.iter()) {
            let should_close = matches!(
                action,
                ManagementAction::ProfitTake { .. }
                    | ManagementAction::DefensiveClose { .. }
                    | ManagementAction::ForceCloseLong { .. }
                    | ManagementAction::Roll { .. }
            );
            if !should_close { continue; }
            let days_held = self.positions.iter().find(|p| p.id == *pos_id)
                .map(|p| self.calculate_days_between(&p.entry_date, date))
                .unwrap_or(0);
            self.close_position_by_id(*pos_id, date, spot, sigma, days_held);
        }
    }
    
    fn generate_result(&self, symbol: &str, start_date: String, end_date: String) -> BacktestResult {
        let metrics = PerformanceMetrics::calculate(
            &self.positions,
            &self.trades,
            self.config.initial_capital,
            &self.equity_curve,
            self.config.risk_free_rate,
        );
        
        BacktestResult {
            symbol: symbol.to_string(),
            start_date,
            end_date,
            initial_capital: self.config.initial_capital,
            final_capital: self.current_capital,
            is_paper: false,
            positions: self.positions.clone(),
            trades: self.trades.clone(),
            equity_curve: self.equity_curve.clone(),
            metrics,
        }
    }
}

#[cfg(test)]
mod correctness_regression_tests {
    // Regression tests for TestFiles/DollarBill_RECOMMENDED_CHANGES.md items #1, #2, #6.
    use super::*;

    fn day(date: &str, close: f64) -> HistoricalDay {
        HistoricalDay { date: date.to_string(), close }
    }

    #[test]
    fn equity_values_long_and_short_inventory_without_double_counting_premiums() {
        for quantity in [2, -2] {
            let mut engine = BacktestEngine::new(BacktestConfig { initial_capital: 10_000.0, ..Default::default() });
            let initial = engine.current_capital;
            let mut pos = Position::new(0, "TEST".into(), OptionType::Put,
                ExerciseStyle::European, 100.0, quantity, 5.0, "2024-01-01".into(), 100.0, None);
            engine.current_capital -= 5.0 * quantity as f64 * 100.0 + 1.0;
            engine.positions.push(pos.clone());
            assert_eq!(engine.total_equity(), initial - 1.0);
            pos.update_unrealized_pnl(6.0);
            engine.positions[0] = pos;
            assert_eq!(engine.total_equity(), initial - 1.0 + quantity as f64 * 100.0);
            assert!(engine.risk_guards_allow_entry());
            engine.positions[0].close(6.0, "2024-01-02".into(), 100.0, 1);
            engine.current_capital += 6.0 * quantity as f64 * 100.0 - 1.0;
            assert_eq!(engine.total_equity(), initial - 2.0 + quantity as f64 * 100.0);
        }
    }

    #[test]
    fn rolling_volatility_is_trailing_and_independent_of_future_data() {
        let engine = BacktestEngine::new(BacktestConfig::default());
        let data: Vec<_> = (0..100).map(|i| day("2024-01-01", if i % 2 == 0 { 100.0 } else { 102.0 })).collect();
        let full = engine.calculate_rolling_volatility(&data, 20);
        let prefix = engine.calculate_rolling_volatility(&data[..40], 20);
        assert_eq!(&full[..40], prefix.as_slice());
        let log_return = (102.0_f64 / 100.0).ln();
        // Nineteen alternating returns: ten positive, nine negative.
        let expected = (log_return.powi(2) - (log_return / 19.0).powi(2)).sqrt() * 252.0_f64.sqrt();
        assert!((full[19] - expected).abs() < 1e-12);
        assert!((full[39] - expected).abs() < 1e-12);
        let mut changed = data.clone();
        changed[0].close = 10_000.0;
        let changed_vol = engine.calculate_rolling_volatility(&changed, 20);
        assert_eq!(changed_vol[20], full[20], "observations outside the window must not contribute");
        assert!(engine.calculate_rolling_volatility(&[], 20).is_empty());
        assert_eq!(engine.calculate_rolling_volatility(&data[..1], 20), vec![0.25]);
    }

    /// #1 — a position still open when the backtest ends must be liquidated using the
    /// *last* historical observation, not the first.
    #[test]
    fn final_liquidation_uses_last_day_not_first() {
        let data = vec![
            day("2024-01-01", 100.0),
            day("2024-01-02", 110.0),
            day("2024-01-03", 120.0),
        ];

        let config = BacktestConfig {
            // Disable every early-exit path so the manually-inserted position
            // survives untouched until the post-loop final liquidation.
            max_days_hold: 1_000_000,
            stop_loss_pct: None,
            take_profit_pct: None,
            short_take_profit_pct: None,
            short_stop_loss_pct: None,
            ..Default::default()
        };
        let mut engine = BacktestEngine::new(config);

        // Insert an open long call directly, bypassing the entry pipeline so the
        // test isolates the end-of-backtest liquidation step.
        engine.positions.push(Position::new(
            0,
            "TEST".to_string(),
            OptionType::Call,
            ExerciseStyle::European,
            100.0,   // strike
            1,       // long 1 contract
            1.0,     // entry premium (irrelevant to this test)
            "2024-01-01".to_string(),
            100.0,   // entry spot
            None,
        ));

        let result = engine.run_with_signals("TEST", data, |_symbol, _spot, _day_idx, _hist_vols| Vec::new());
        assert_eq!(result.equity_curve.equity.last().copied(), Some(result.final_capital));
        assert_eq!(result.equity_curve.dates.len(), 3, "settlement must update the final day, not add a duplicate return");

        let pos = engine.positions.first().expect("position must still be present");
        assert!(matches!(pos.status, PositionStatus::Closed), "position must be closed by end of backtest");
        assert_eq!(pos.exit_date.as_deref(), Some("2024-01-03"), "must liquidate using the LAST day's date");
        assert_eq!(pos.exit_spot, Some(120.0), "must liquidate using the LAST day's price, not the first");
    }

    /// #2 — iron condor max loss (and therefore position sizing) must use the wider
    /// wing width, not the distance between the two short strikes.
    #[test]
    fn iron_condor_sizes_by_wing_width_not_short_strike_distance() {
        let spot = 100.0;
        let sell_call_strike = 105.0;
        let buy_call_strike = 108.0;   // call wing = 3
        let sell_put_strike = 95.0;
        let buy_put_strike = 80.0;     // put wing = 15 (the wider wing)
        // Short-strike distance (the old, wrong formula) would be 105 - 95 = 10,
        // which is neither wing width — a good discriminating test case.
        let days_to_expiry = 30;
        let volatility = 0.20;

        let config = BacktestConfig::default();
        let risk_free_rate = config.risk_free_rate;
        let mut engine = BacktestEngine::new(config);
        let initial_capital = engine.current_capital;

        let time_to_expiry = days_to_expiry as f64 / 365.0;
        let sell_call_price = black_scholes_merton_call(spot, sell_call_strike, time_to_expiry, risk_free_rate, volatility, 0.0).price;
        let buy_call_price = black_scholes_merton_call(spot, buy_call_strike, time_to_expiry, risk_free_rate, volatility, 0.0).price;
        let sell_put_price = black_scholes_merton_put(spot, sell_put_strike, time_to_expiry, risk_free_rate, volatility, 0.0).price;
        let buy_put_price = black_scholes_merton_put(spot, buy_put_strike, time_to_expiry, risk_free_rate, volatility, 0.0).price;
        let net_premium = sell_call_price + sell_put_price - buy_call_price - buy_put_price;

        let call_width: f64 = (buy_call_strike - sell_call_strike).abs();
        let put_width: f64 = (sell_put_strike - buy_put_strike).abs();
        let expected_max_loss = call_width.max(put_width) - net_premium;
        let max_loss_per_contract = expected_max_loss.abs() * 100.0;
        let expected_contracts = ((initial_capital * 0.02) / max_loss_per_contract) as usize;
        let expected_contracts = expected_contracts.max(1).min(10) as i32;

        engine.open_iron_condor(
            "TEST", spot,
            sell_call_strike, buy_call_strike, sell_put_strike, buy_put_strike,
            days_to_expiry, "2024-01-01", volatility,
        );

        assert_eq!(engine.positions.len(), 4, "iron condor must open exactly 4 legs");
        for pos in &engine.positions {
            assert_eq!(
                pos.quantity.abs(), expected_contracts,
                "leg size must be derived from the wider wing width, not the short-strike distance"
            );
        }
    }

    /// #6 — the custom signal callback must never see volatility observations
    /// beyond the current simulated day (no lookahead).
    #[test]
    fn signal_fn_cannot_see_future_volatility() {
        let data = vec![
            day("2024-01-01", 100.0),
            day("2024-01-02", 101.0),
            day("2024-01-03", 102.0),
            day("2024-01-04", 103.0),
        ];
        let mut engine = BacktestEngine::new(BacktestConfig::default());
        let seen_lengths = std::cell::RefCell::new(Vec::new());

        engine.run_with_signals("TEST", data, |_symbol, _spot, day_idx, hist_vols| {
            seen_lengths.borrow_mut().push((day_idx, hist_vols.len()));
            Vec::new()
        });

        for (day_idx, len) in seen_lengths.borrow().iter() {
            assert_eq!(*len, day_idx + 1, "signal_fn must only see volatility up to and including today");
        }
    }

    /// #5 — short positions must be managed via the shared
    /// `risk::position_management::manage_open_positions` layer, evaluated
    /// against the SIMULATED date. Regression guard: an earlier version of
    /// this integration passed `Utc::now()` (real wall-clock time) into the
    /// shared layer, which made every short position in a historical ("2024")
    /// backtest look instantly expired and close for a guaranteed loss on the
    /// very first day. A flat, low-vol synthetic market must instead let most
    /// deep-OTM short strangles decay to a profitable close.
    #[test]
    fn short_positions_use_simulated_date_not_wall_clock() {
        let mut data = Vec::new();
        let mut price = 100.0;
        for i in 0..60 {
            let date = (chrono::NaiveDate::from_ymd_opt(2024, 1, 1).unwrap() + chrono::Duration::days(i))
                .format("%Y-%m-%d").to_string();
            // Tiny alternating wiggle — stays essentially flat, deep OTM strangles should decay profitably.
            price *= if i % 2 == 0 { 1.001 } else { 0.999 };
            data.push(day(&date, price));
        }

        let config = BacktestConfig {
            initial_capital: 100_000.0,
            max_positions: 3,
            days_to_expiry: 30,
            max_days_hold: 25,
            ..Default::default()
        };
        let mut engine = BacktestEngine::new(config);

        let result = engine.run_with_signals("TEST", data, |_symbol, spot, _day_idx, hist_vols| {
            let hist_vol = hist_vols.last().copied().unwrap_or(0.20);
            vec![
                SignalAction::SellCall { strike: spot * 1.10, days_to_expiry: 30, volatility: hist_vol },
                SignalAction::SellPut  { strike: spot * 0.90, days_to_expiry: 30, volatility: hist_vol },
            ]
        });

        assert!(result.metrics.total_trades > 5, "test setup should have produced several trades");
        assert!(
            result.metrics.win_rate > 0.0,
            "deep-OTM short strangles in a flat market must show SOME wins — \
             a 0% win rate indicates every position was force-closed on day one \
             (the Utc::now()-vs-simulated-date bug)"
        );
    }
}


