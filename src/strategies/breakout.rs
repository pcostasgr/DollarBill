// Breakout Strategy — IV expansion / compression detection
//
// Rationale: a large gap between implied and realised volatility signals
// that the market is pricing in a regime change ("breakout").  When IV
// expands sharply above historical vol *and* the model confirms, we buy
// a long iron butterfly (configurable via `BreakoutConfig`) to capture the expected large move with limited risk.
// Conversely, when IV is compressing toward historical vol (consolidation),
// we sell straddles to harvest theta.
//
// All signals are deterministic functions of inputs — no SystemTime, no RNG.

use super::{TradingStrategy, TradeSignal, SignalAction, RiskParams};
use serde::{Deserialize, Serialize};

/// Which options structure a confirmed breakout opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BreakoutStructure {
    /// Debit, long vol: buy the ATM straddle, sell the wings. Matches the
    /// strategy's thesis (profit from the expected large move, limited risk).
    LongIronButterfly,
    /// Credit, short vol: sell the ATM straddle, buy the wings. This is what
    /// the bot traded before 2026-12-16 — the opposite of the thesis.
    ShortIronButterfly,
}

/// File-controlled Breakout parameters (`config/trading_bot_config.json` →
/// `bot_runtime.breakout`). Every field has a default so older files still load.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BreakoutConfig {
    /// Informational lookback hint.
    pub consolidation_period: usize,
    /// Minimum IV-expansion ratio (market_iv / historical_vol − 1) to fire.
    pub breakout_threshold: f64,
    /// Minimum model-IV / historical-vol ratio for confirmation.
    pub confirmation_threshold: f64,
    /// Minimum market IV (absolute) to trade at all.
    pub min_iv: f64,
    /// Structure opened on a confirmed breakout.
    pub breakout_structure: BreakoutStructure,
    /// Butterfly wing distance from the centre strike, as a fraction of spot.
    pub breakout_wing_pct: f64,
    /// Target days to expiry for the breakout butterfly.
    pub breakout_dte: usize,
    /// Below this IV expansion the market counts as consolidating.
    pub consolidation_max_expansion: f64,
    /// Target days to expiry for the consolidation short straddle.
    pub consolidation_dte: usize,
}

impl Default for BreakoutConfig {
    fn default() -> Self {
        Self {
            consolidation_period: 15,
            breakout_threshold: 0.20,     // IV must be ≥ 20% above realised vol
            confirmation_threshold: 1.05, // model IV must also be ≥ 5% above HV
            min_iv: 0.12,
            breakout_structure: BreakoutStructure::LongIronButterfly,
            breakout_wing_pct: 0.05,
            breakout_dte: 14,
            consolidation_max_expansion: 0.05,
            consolidation_dte: 30,
        }
    }
}

#[derive(Clone)]
pub struct BreakoutStrategy {
    /// Informational lookback hint
    pub consolidation_period: usize,
    /// Minimum IV-expansion ratio (market_iv / historical_vol − 1) to fire a
    /// breakout signal.
    pub breakout_threshold: f64,
    /// Minimum model-IV / historical-vol ratio for confirmation
    pub confirmation_threshold: f64,
    /// Minimum market IV (absolute) to trade at all
    pub min_iv: f64,
    pub breakout_structure: BreakoutStructure,
    pub breakout_wing_pct: f64,
    pub breakout_dte: usize,
    pub consolidation_max_expansion: f64,
    pub consolidation_dte: usize,
}

impl Default for BreakoutStrategy {
    fn default() -> Self {
        Self::new()
    }
}

impl BreakoutStrategy {
    pub fn new() -> Self {
        Self::from_config(&BreakoutConfig::default())
    }

    pub fn from_config(c: &BreakoutConfig) -> Self {
        Self {
            consolidation_period: c.consolidation_period,
            breakout_threshold: c.breakout_threshold,
            confirmation_threshold: c.confirmation_threshold,
            min_iv: c.min_iv,
            breakout_structure: c.breakout_structure,
            breakout_wing_pct: c.breakout_wing_pct,
            breakout_dte: c.breakout_dte,
            consolidation_max_expansion: c.consolidation_max_expansion,
            consolidation_dte: c.consolidation_dte,
        }
    }

    pub fn with_config(period: usize, threshold: f64, confirmation: f64, min_iv: f64) -> Self {
        Self::from_config(&BreakoutConfig {
            consolidation_period: period,
            breakout_threshold: threshold,
            confirmation_threshold: confirmation,
            min_iv,
            ..BreakoutConfig::default()
        })
    }

    /// Measure the IV-expansion factor: how far market IV exceeds realised vol.
    ///
    /// Returns (expansion_factor, model_confirms).
    ///   expansion_factor = market_iv / historical_vol − 1   (positive = IV expanding)
    ///   model_confirms   = model_iv / historical_vol ≥ confirmation_threshold
    fn detect_iv_breakout(
        &self,
        market_iv: f64,
        model_iv: f64,
        historical_vol: f64,
    ) -> (f64, bool) {
        if historical_vol <= 1e-9 {
            return (0.0, false);
        }
        let expansion = market_iv / historical_vol - 1.0;
        let model_ratio = model_iv / historical_vol;
        (expansion, model_ratio >= self.confirmation_threshold)
    }
}

impl TradingStrategy for BreakoutStrategy {
    fn name(&self) -> &str {
        "Breakout"
    }

    fn generate_signals(
        &self,
        symbol: &str,
        spot: f64,
        market_iv: f64,
        model_iv: f64,
        historical_vol: f64,
    ) -> Vec<TradeSignal> {
        if market_iv < self.min_iv {
            return vec![];
        }

        let (expansion, model_confirms) = self.detect_iv_breakout(market_iv, model_iv, historical_vol);

        if expansion >= self.breakout_threshold && model_confirms {
            // IV expanding sharply and model agrees → breakout regime.
            // Default: long iron butterfly — limited risk, profits from a large move.
            let (center_strike, wing_width, days_to_expiry) =
                (spot, spot * self.breakout_wing_pct, self.breakout_dte);
            let action = match self.breakout_structure {
                BreakoutStructure::LongIronButterfly =>
                    SignalAction::LongIronButterfly { center_strike, wing_width, days_to_expiry },
                BreakoutStructure::ShortIronButterfly =>
                    SignalAction::IronButterfly { center_strike, wing_width, days_to_expiry },
            };
            let strength = ((expansion - self.breakout_threshold) * 5.0).min(1.0);
            let confidence = (strength * 0.7 + 0.2).min(0.9); // 20%–90%

            vec![TradeSignal {
                symbol: symbol.to_string(),
                action,
                strike: spot,
                expiry_days: days_to_expiry,
                confidence,
                edge: (market_iv - model_iv).abs() * spot * 0.5
                    + historical_vol * spot * 0.2,
                strategy_name: self.name().to_string(),
            }]
        } else if expansion < self.consolidation_max_expansion {
            // IV close to or below realised vol → consolidation.
            // Sell straddle to harvest theta in a range-bound market.
            let compression = (1.0 - expansion.max(0.0) / self.consolidation_max_expansion) * 0.5; // 0–0.5
            if compression > 0.2 {
                vec![TradeSignal {
                    symbol: symbol.to_string(),
                    action: SignalAction::SellStraddle { strike: spot, days_to_expiry: self.consolidation_dte },
                    strike: spot,
                    expiry_days: self.consolidation_dte,
                    confidence: compression.min(0.85),
                    edge: market_iv * spot * 0.3,
                    strategy_name: self.name().to_string(),
                }]
            } else {
                vec![]
            }
        } else {
            // Moderate IV expansion, no clear breakout — no signal
            vec![]
        }
    }

    fn risk_params(&self) -> RiskParams {
        RiskParams {
            max_position_size: 60000.0,
            max_delta: 40.0,
            max_vega: 180.0,
            stop_loss_pct: 2.5,
        }
    }
}
#[cfg(test)]
mod config_tests {
    use super::*;

    #[test]
    fn structure_wings_and_dte_come_from_config() {
        let cfg: BreakoutConfig = serde_json::from_str(r#"{
            "breakout_structure": "short_iron_butterfly",
            "breakout_wing_pct": 0.08, "breakout_dte": 21 }"#).unwrap();
        assert_eq!(cfg.min_iv, BreakoutConfig::default().min_iv, "missing fields keep defaults");
        let s = BreakoutStrategy::from_config(&cfg);
        let sig = &s.generate_signals("TSLA", 200.0, 0.55, 0.45, 0.30)[0];
        match sig.action {
            SignalAction::IronButterfly { wing_width, days_to_expiry, .. } => {
                assert!((wing_width - 16.0).abs() < 1e-9);
                assert_eq!(days_to_expiry, 21);
            }
            ref other => panic!("expected short fly, got {other:?}"),
        }
        assert_eq!(sig.expiry_days, 21);
    }

    #[test]
    fn default_is_long_iron_butterfly() {
        let sig = &BreakoutStrategy::new().generate_signals("TSLA", 200.0, 0.55, 0.45, 0.30)[0];
        assert!(matches!(sig.action, SignalAction::LongIronButterfly { days_to_expiry: 14, .. }));
    }
}
