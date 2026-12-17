/// Shared position management layer — called identically by both the live bot
/// and the backtesting engine so there is zero drift between the two paths.
///
/// Responsibilities:
///   - Batch all open positions and emit `ManagementAction` per position
///   - Force-close residual long-premium legs when `block_long_premium = true`
///   - Emit delta alerts when portfolio |Δ| exceeds threshold
///   - Respect `protected_equity` set so intentional long stock is not sold
use crate::alpaca::occ::parse_occ;
use crate::portfolio::position_monitor::{
    CloseDecision, CloseReason, PositionMonitor, PositionMonitorConfig, PositionSnapshot,
};
use std::collections::HashSet;

// ── Public types ──────────────────────────────────────────────────────────────

/// A snapshot of one open position sufficient for management decisions.
/// Both live_bot (from SQLite records) and backtesting (from Position structs)
/// must fill this in before calling `manage_open_positions`.
#[derive(Debug, Clone)]
pub struct ManagedPosition {
    pub symbol: String,
    pub occ_symbol: Option<String>,
    /// Negative = short, positive = long.
    pub qty: f64,
    pub entry_premium: Option<f64>,
    pub expires_at: Option<String>,
    pub entry_date: String,
    pub roll_count: i32,
    /// Current market price of the option (mark).
    pub current_mark: f64,
    /// Current spot price of the underlying.
    pub spot: f64,
    /// Implied vol used for BSM repricing (use HV if live IV unavailable).
    pub sigma: f64,
}

/// Action the caller must take for a given position.
#[derive(Debug, Clone, PartialEq)]
pub enum ManagementAction {
    Hold,
    /// Close for profit (credit target, profit target, or max days).
    /// `deferrable` is true only for discretionary profit exits (credit or
    /// profit target) that a minimum hold time may delay; expiry-driven
    /// closes are never deferrable.
    ProfitTake { symbol: String, occ: Option<String>, reason: String, deferrable: bool },
    /// Roll out to a new expiry.
    Roll { symbol: String, occ: Option<String>, new_dte_days: u32, roll_number: i32 },
    /// Defensive close — underlying breached strike zone or stop loss hit.
    DefensiveClose { symbol: String, occ: Option<String>, reason: String },
    /// Force-close a long-premium leg that should not exist.
    ForceCloseLong { symbol: String, occ: Option<String> },
    /// Portfolio delta has exceeded the threshold; no new action required, but
    /// caller should emit an alert and optionally flatten the highest-delta position.
    /// `portfolio_delta` is dollar delta; `threshold` is a fraction of equity.
    DeltaAlert { portfolio_delta: f64, threshold: f64 },
}

/// Configuration for the management layer.
/// Should be populated from the same JSON config that governs entry guards.
#[derive(Debug, Clone)]
pub struct ManagementConfig {
    /// Close short options when this fraction of the original credit has been captured.
    /// Default: 0.50 (50%).
    pub credit_target_pct: f64,
    /// Roll (or close if max_rolls reached) when DTE falls to this value.
    /// Default: 21.
    pub roll_before_dte: u32,
    /// Maximum number of rolls before force-closing instead.
    pub max_rolls: u32,
    /// New DTE target when rolling.
    pub roll_dte_days: u32,
    /// Risk-free rate used for BSM repricing.
    pub risk_free_rate: f64,
    /// Profit target as a fraction of entry premium (e.g. 0.25 = 25% remaining).
    pub profit_target_pct: f64,
    /// Stop loss as a multiple of entry premium (e.g. 2.0 = 200% of original).
    pub stop_loss_pct: f64,
    /// Force-close any position open longer than this many calendar days.
    pub max_position_days: i64,
    /// ITM proximity fraction that triggers emergency close.
    pub itm_proximity_pct: f64,
    /// Roll zone fraction (wider than itm_proximity_pct).
    pub roll_trigger_pct: f64,
    /// When true, any long-premium option position that is not hedging a short
    /// on the same underlying+expiry must be force-closed.
    pub block_long_premium: bool,
    /// Portfolio |Δ| threshold expressed as a fraction of equity.
    /// Emit `DeltaAlert` when breached. 0.0 = disabled.
    pub max_portfolio_delta_pct: f64,
    /// Set of equity symbols the bot intentionally holds long (never auto-sell).
    pub protected_equity: HashSet<String>,
    /// Max notional risk per underlying as a fraction of equity
    /// (strike × |qty| × 100 ≤ equity × limit).  0.0 = disabled.
    /// Default: 0.06 (6% per symbol — stops concentration before it's catastrophic).
    pub max_risk_per_symbol_pct: f64,
    /// Multi-leg structures with capped risk: take profit once P&L reaches this
    /// fraction of the structure's max gain (0.50 = half the max gain). Must be
    /// in (0, 1); 0.0 disables. Replaces the credit-multiple rules for them.
    pub structure_profit_pct: f64,
    /// Multi-leg structures with capped risk: stop once the loss reaches this
    /// fraction of the structure's max loss. Must be in (0, 1); 0.0 disables.
    pub structure_stop_pct: f64,
    /// Trading days, for closing on the last session before expiry.
    pub calendar: std::sync::Arc<crate::market_data::trading_calendar::TradingCalendar>,
}

impl ManagementConfig {
    /// Reject settings under which a structure exit could never fire.
    /// A fraction of max gain/loss is only reachable before expiry when it is
    /// strictly between 0 and 1; 0.0 explicitly disables the rule.
    pub fn validate(&self) -> Result<(), String> {
        for (name, v) in [("structure_profit_pct", self.structure_profit_pct),
                          ("structure_stop_pct", self.structure_stop_pct)] {
            if !(v == 0.0 || (v > 0.0 && v < 1.0)) {
                return Err(format!("{name} = {v} is unreachable: use a fraction in (0, 1), or 0 to disable"));
            }
        }
        if self.structure_profit_pct == 0.0 && self.structure_stop_pct == 0.0 {
            return Err("structure_profit_pct and structure_stop_pct are both 0: \
                multi-leg positions would only ever close at expiry".into());
        }
        Ok(())
    }
}

impl Default for ManagementConfig {
    fn default() -> Self {
        Self {
            credit_target_pct:        0.50,
            roll_before_dte:          21,
            max_rolls:                2,
            roll_dte_days:            30,
            risk_free_rate:           0.045,
            profit_target_pct:        0.25,
            stop_loss_pct:            2.0,
            max_position_days:        45,
            itm_proximity_pct:        0.03,
            roll_trigger_pct:         0.05,
            block_long_premium:       true,
            max_portfolio_delta_pct:  0.003,
            protected_equity:         HashSet::new(),
            max_risk_per_symbol_pct:  0.06,
            structure_profit_pct:     0.50,
            structure_stop_pct:       0.50,
            calendar:                 Default::default(),
        }
    }
}

// ── Core function ─────────────────────────────────────────────────────────────

/// Evaluate all open positions and return one `ManagementAction` per position,
/// plus optional `DeltaAlert` entries appended at the end.
///
/// Callers must execute every non-`Hold` action before the next tick.
/// The function is pure — it never submits orders or mutates state.
///
/// `equity` is the current mark-to-market account equity, used for the
/// per-symbol concentration check.  Pass `0.0` to skip that check.
///
/// `today` is the date used for all DTE/expiry math. Live callers pass
/// `chrono::Utc::now().date_naive()`; the backtester passes the simulated
/// date so expiry/roll decisions are evaluated against simulated time, not
/// wall-clock time.
pub fn manage_open_positions(
    positions: &[ManagedPosition],
    config: &ManagementConfig,
    equity: f64,
    today: chrono::NaiveDate,
) -> Vec<ManagementAction> {
    let monitor = PositionMonitor::new(PositionMonitorConfig {
        profit_target_pct:     config.profit_target_pct,
        stop_loss_pct:         config.stop_loss_pct,
        max_position_days:     config.max_position_days,
        itm_proximity_pct:     config.itm_proximity_pct,
        roll_trigger_pct:      config.roll_trigger_pct,
        roll_dte_days:         config.roll_dte_days,
        max_rolls:             config.max_rolls,
        reentry_cooldown_secs: 0,
        credit_target_pct:     config.credit_target_pct,
        roll_before_dte:       config.roll_before_dte as i64,
        risk_free_rate:        config.risk_free_rate,
        calendar:              config.calendar.clone(),
    });

    let mut actions: Vec<ManagementAction> = Vec::new();
    let mut portfolio_delta: f64 = 0.0;

    for pos in positions {
        let occ_parts = pos.occ_symbol.as_deref().and_then(parse_occ);
        let strike    = occ_parts.as_ref().map(|p| p.strike);
        let is_call   = occ_parts.as_ref().map(|p| p.is_call);

        // ── Portfolio delta accumulation (BSM approximation) ──────────────
        // Convert share delta to dollars before comparing with account equity.
        if let (Some(k), Some(is_call_flag)) = (strike, is_call) {
            if k > 0.0 && pos.spot > 0.0 {
                use crate::models::bs_mod::{black_scholes_call, black_scholes_put};
                let expires_days = pos.expires_at.as_deref()
                    .and_then(|s| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
                    .map(|d| (d - today).num_days().max(0))
                    .unwrap_or(30);
                let t = (expires_days as f64 / 365.0).max(1.0 / 365.0);
                let greeks = if is_call_flag {
                    black_scholes_call(pos.spot, k, t, config.risk_free_rate, pos.sigma)
                } else {
                    black_scholes_put(pos.spot, k, t, config.risk_free_rate, pos.sigma)
                };
                portfolio_delta += greeks.delta * pos.qty * 100.0 * pos.spot;
            }
        } else if pos.occ_symbol.is_none() {
            portfolio_delta += pos.qty * pos.spot;
        }

        // ── Per-symbol concentration limit ─────────────────────────────────
        if config.max_risk_per_symbol_pct > 0.0 && equity > 0.0 && pos.qty < 0.0 {
            if let Some(k) = strike {
                let notional = k * pos.qty.abs() * 100.0;
                if notional > equity * config.max_risk_per_symbol_pct {
                    actions.push(ManagementAction::DefensiveClose {
                        symbol: pos.symbol.clone(),
                        occ:    pos.occ_symbol.clone(),
                        reason: format!(
                            "CONCENTRATION: notional ${:.0} > {:.0}% of equity ${:.0}",
                            notional, config.max_risk_per_symbol_pct * 100.0, equity
                        ),
                    });
                    continue;
                }
            }
        }

        // ── Long-premium force-close gate ─────────────────────────────────
        if config.block_long_premium && pos.qty > 0.0 && pos.occ_symbol.is_some() {            // Only force-close if it is NOT hedging a short on the same root+expiry
            let is_hedge = positions.iter().any(|other| {
                if other.symbol == pos.symbol && other.occ_symbol == pos.occ_symbol {
                    return false;
                }
                if other.qty >= 0.0 { return false; }
                parse_occ(other.occ_symbol.as_deref().unwrap_or(""))
                    .zip(occ_parts.as_ref())
                    .map(|(o, p)| o.root == p.root && o.expiry == p.expiry)
                    .unwrap_or(false)
            });
            if !is_hedge {
                actions.push(ManagementAction::ForceCloseLong {
                    symbol: pos.symbol.clone(),
                    occ:    pos.occ_symbol.clone(),
                });
                continue;
            }
        }

        // ── Position monitor decision ──────────────────────────────────────
        let snapshot = PositionSnapshot {
            symbol:        pos.symbol.clone(),
            occ_symbol:    pos.occ_symbol.clone(),
            entry_premium: pos.entry_premium,
            expires_at:    pos.expires_at.clone(),
            entry_date:    pos.entry_date.clone(),
            roll_count:    pos.roll_count,
            strike,
            is_call,
        };
        let action = match monitor.evaluate(&snapshot, pos.spot, pos.sigma, today) {
            CloseDecision::Hold => ManagementAction::Hold,
            CloseDecision::Close(reason) => {
                let reason_str = match &reason {
                    CloseReason::CreditTargetReached { pct_captured } =>
                        format!("credit {:.0}% captured", pct_captured * 100.0),
                    CloseReason::ProfitTarget { pct_remaining } =>
                        format!("profit target ({:.0}% remaining)", pct_remaining * 100.0),
                    CloseReason::StopLoss { pct_of_entry } =>
                        format!("stop loss ({:.0}% of entry)", pct_of_entry * 100.0),
                    CloseReason::ItmProximity { spot, strike } =>
                        format!("ITM proximity spot={:.2} strike={:.2}", spot, strike),
                    CloseReason::Expired       => "expired".into(),
                    CloseReason::OneDte        => "last trading day before expiry".into(),
                    CloseReason::MaxDaysElapsed { days } =>
                        format!("max days elapsed ({}d)", days),
                    CloseReason::EarlyDteRoll { dte } =>
                        format!("max rolls reached at {} DTE", dte),
                    CloseReason::MaxRollsReached => "max rolls reached".into(),
                    CloseReason::StaleRecord   => "stale record".into(),
                };
                // Distinguish profit-take from defensive close
                let is_profit = matches!(
                    reason,
                    CloseReason::CreditTargetReached { .. }
                    | CloseReason::ProfitTarget { .. }
                    | CloseReason::Expired
                    | CloseReason::OneDte
                    | CloseReason::MaxDaysElapsed { .. }
                );
                if is_profit {
                    let deferrable = matches!(
                        reason,
                        CloseReason::CreditTargetReached { .. } | CloseReason::ProfitTarget { .. }
                    );
                    ManagementAction::ProfitTake {
                        symbol: pos.symbol.clone(),
                        occ:    pos.occ_symbol.clone(),
                        reason: reason_str,
                        deferrable,
                    }
                } else {
                    ManagementAction::DefensiveClose {
                        symbol: pos.symbol.clone(),
                        occ:    pos.occ_symbol.clone(),
                        reason: reason_str,
                    }
                }
            }
            CloseDecision::Roll { new_dte_days, roll_number, .. } => {
                ManagementAction::Roll {
                    symbol:       pos.symbol.clone(),
                    occ:          pos.occ_symbol.clone(),
                    new_dte_days,
                    roll_number,
                }
            }
        };
        actions.push(action);

    }

    // ── Portfolio delta alert ──────────────────────────────────────────────
    if config.max_portfolio_delta_pct > 0.0 && equity > 0.0
        && portfolio_delta.abs() > equity * config.max_portfolio_delta_pct {
        // Dollar delta and equity are both measured in dollars.
        actions.push(ManagementAction::DeltaAlert {
            portfolio_delta,
            threshold: config.max_portfolio_delta_pct,
        });
    }

    actions
}

/// Evaluate a multi-leg position (vertical, condor, butterfly) as ONE structure.
///
/// Per-leg checks that are still meaningful leg by leg (expiry/1-DTE, max days,
/// concentration, unhedged-long, portfolio delta) run through
/// [`manage_open_positions`]. The per-leg profit/stop/credit/roll checks are
/// disabled there: they treat every leg as a standalone short option, so a long
/// wing losing value reads as "profit" and closes the whole structure.
///
/// Instead the profit target, credit target and stop loss are applied to the
/// structure's net value, built from each leg's `current_mark` (market price).
/// If any leg has no valid mark (NaN or negative), the P&L check is skipped for
/// this tick rather than guessed.
///
/// Ratios keep the single-leg meaning: for a credit structure,
/// `ratio = cost_to_close / credit_received` (0.10 = 10% of the credit left,
/// 2.0 = closing costs twice the credit).
pub fn manage_structure(
    legs: &[ManagedPosition],
    config: &ManagementConfig,
    equity: f64,
    today: chrono::NaiveDate,
) -> Vec<ManagementAction> {
    let leg_config = ManagementConfig {
        credit_target_pct: 0.0,
        profit_target_pct: f64::NEG_INFINITY,
        stop_loss_pct:     f64::INFINITY,
        roll_before_dte:   0,
        roll_trigger_pct:  0.0,
        ..config.clone()
    };
    let mut actions = manage_open_positions(legs, &leg_config, equity, today);
    if let Some(action) = structure_pnl_action(legs, config) {
        actions.push(action);
    }
    actions
}

/// Expiration payoff bounds of a structure, in the same units as its P&L
/// (per share, summed over signed leg quantities; ×100 for dollars).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RiskProfile {
    /// Best payoff at expiry, entry premium included.
    pub max_gain: f64,
    /// Worst payoff at expiry as a positive number, entry premium included.
    pub max_loss: f64,
}

/// Max gain and max loss at expiry for a structure whose payoff is capped on
/// both sides. `None` when either side is unbounded (net long or short calls),
/// when legs span several expiries, or when an entry price is unknown.
///
/// The payoff is piecewise linear with kinks only at the strikes, so with net
/// call quantity zero its extremes lie at spot 0 or at a strike.
pub fn risk_profile(legs: &[ManagedPosition]) -> Option<RiskProfile> {
    let mut expiry: Option<String> = None;
    let mut parts = Vec::with_capacity(legs.len());
    let mut credit = 0.0;
    for leg in legs {
        let occ = parse_occ(leg.occ_symbol.as_deref()?)?;
        let entry = leg.entry_premium.filter(|e| e.is_finite() && *e >= 0.0)?;
        if !leg.qty.is_finite() || leg.qty == 0.0 { return None; }
        if expiry.get_or_insert_with(|| occ.expiry_str.clone()) != &occ.expiry_str { return None; }
        credit += -leg.qty * entry;
        parts.push((occ.is_call, occ.strike, leg.qty));
    }
    if parts.is_empty() { return None; }
    let net_calls: f64 = parts.iter().filter(|p| p.0).map(|p| p.2).sum();
    if net_calls.abs() > 1e-9 { return None; }
    let payoff = |spot: f64| credit + parts.iter().map(|&(is_call, k, q)|
        q * if is_call { (spot - k).max(0.0) } else { (k - spot).max(0.0) }).sum::<f64>();
    let (lo, hi) = std::iter::once(0.0).chain(parts.iter().map(|p| p.1))
        .map(payoff)
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| (lo.min(v), hi.max(v)));
    let profile = RiskProfile { max_gain: hi, max_loss: -lo };
    (profile.max_gain.is_finite() && profile.max_loss.is_finite()
        && profile.max_gain > 0.0 && profile.max_loss > 0.0).then_some(profile)
}

/// Which P&L exits apply to a position and where they sit, for logging and
/// for refusing positions that nothing but expiry could ever close.
#[derive(Debug, Clone, PartialEq)]
pub enum ExitPlan {
    /// Single leg: managed by the per-leg credit/stop/ITM rules.
    SingleLeg,
    /// Capped-risk structure: exits as fractions of max gain / max loss.
    /// Dollar levels are `None` when that rule is disabled.
    RiskBased { profile: RiskProfile, take_profit_at: Option<f64>, stop_at: Option<f64> },
    /// Structure without a capped two-sided payoff: legacy credit-multiple rules.
    CreditMultiple,
}

impl ExitPlan {
    /// True when some P&L exit (not only expiry) can close the position.
    pub fn has_pnl_exit(&self) -> bool {
        !matches!(self, ExitPlan::RiskBased { take_profit_at: None, stop_at: None, .. })
    }
}

impl std::fmt::Display for ExitPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let dollars = |v: f64| format!("${:.0}", v * 100.0);
        match self {
            ExitPlan::SingleLeg => write!(f, "single-leg rules"),
            ExitPlan::CreditMultiple => write!(f, "credit-multiple rules (payoff not capped on both sides)"),
            ExitPlan::RiskBased { profile, take_profit_at, stop_at } => {
                let tp = take_profit_at.map(|v| format!("+{}", dollars(v))).unwrap_or_else(|| "off".into());
                let sl = stop_at.map(|v| format!("-{}", dollars(v))).unwrap_or_else(|| "off".into());
                write!(f, "take profit {tp} of max gain {}, stop {sl} of max loss {}",
                    dollars(profile.max_gain), dollars(profile.max_loss))
            }
        }
    }
}

/// The exit plan `manage_structure` applies to these legs under `config`.
pub fn exit_plan(legs: &[ManagedPosition], config: &ManagementConfig) -> ExitPlan {
    if legs.len() <= 1 { return ExitPlan::SingleLeg; }
    match risk_profile(legs) {
        Some(profile) => ExitPlan::RiskBased {
            profile,
            take_profit_at: (config.structure_profit_pct > 0.0)
                .then_some(config.structure_profit_pct * profile.max_gain),
            stop_at: (config.structure_stop_pct > 0.0)
                .then_some(config.structure_stop_pct * profile.max_loss),
        },
        None => ExitPlan::CreditMultiple,
    }
}

/// Net P&L check for a multi-leg structure; `None` = hold (or marks unknown).
///
/// Capped-risk structures exit at fractions of their max gain and max loss,
/// which are reachable for credit and debit structures alike. A multiple of
/// the entry credit is not: a butterfly can never cost more to close than its
/// widest wing, so a 5x-credit stop never fires. Structures without a capped
/// payoff keep the credit-multiple rules.
fn structure_pnl_action(legs: &[ManagedPosition], config: &ManagementConfig) -> Option<ManagementAction> {
    let symbol = legs.first()?.symbol.clone();
    // Signed so that a credit received / a cost to close are positive.
    let mut entry_credit = 0.0;
    let mut close_cost = 0.0;
    for leg in legs {
        let entry = leg.entry_premium?;
        let mark = leg.current_mark;
        if !(entry.is_finite() && entry >= 0.0 && mark.is_finite() && mark >= 0.0 && leg.qty.is_finite()) {
            return None;
        }
        entry_credit += -leg.qty * entry;
        close_cost   += -leg.qty * mark;
    }
    let pnl = entry_credit - close_cost;            // per share; ×100 for dollars
    let pnl_str = format!("{}${:.0}", if pnl >= 0.0 { "+" } else { "-" }, (pnl * 100.0).abs());
    let profit = |reason: String| ManagementAction::ProfitTake {
        symbol: symbol.clone(), occ: None, reason, deferrable: true,
    };

    if let ExitPlan::RiskBased { profile, take_profit_at, stop_at } = exit_plan(legs, config) {
        if take_profit_at.is_some_and(|level| pnl >= level) {
            return Some(profit(format!("structure took {:.0}% of max gain, P&L {}",
                pnl / profile.max_gain * 100.0, pnl_str)));
        }
        if stop_at.is_some_and(|level| -pnl >= level) {
            return Some(ManagementAction::DefensiveClose {
                symbol, occ: None,
                reason: format!("structure stop: lost {:.0}% of max loss, P&L {}",
                    -pnl / profile.max_loss * 100.0, pnl_str),
            });
        }
        return None;
    }

    let basis = entry_credit.abs();
    if basis < 0.01 {
        return None;
    }
    let ratio = 1.0 - pnl / basis;                  // = close_cost / credit for a credit
    if config.credit_target_pct > 0.0 && ratio <= 1.0 - config.credit_target_pct {
        return Some(profit(format!("structure credit {:.0}% captured, P&L {}", (1.0 - ratio) * 100.0, pnl_str)));
    }
    if ratio <= config.profit_target_pct {
        return Some(profit(format!("structure profit target ({:.0}% of entry remaining), P&L {}", ratio * 100.0, pnl_str)));
    }
    if ratio >= config.stop_loss_pct {
        return Some(ManagementAction::DefensiveClose {
            symbol, occ: None,
            reason: format!("structure stop loss ({:.0}% of entry), P&L {}", ratio * 100.0, pnl_str),
        });
    }
    None
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// IWM iron butterfly from the 2026-12-14 paper session: short 265 C/P,
    /// long 273C / 250P, 14 DTE, credit 6.13.
    fn iwm_fly(marks: [f64; 4]) -> Vec<ManagedPosition> {
        let legs = [("C00265000", -1.0, 3.57), ("C00273000", 1.0, 0.82),
                    ("P00265000", -1.0, 4.20), ("P00250000", 1.0, 0.82)];
        legs.iter().zip(marks).map(|((k, qty, entry), mark)| ManagedPosition {
            symbol: "IWM".into(), occ_symbol: Some(format!("IWM261228{k}")), qty: *qty,
            entry_premium: Some(*entry), expires_at: Some("2026-12-28".into()),
            entry_date: "2026-12-14T15:18:42Z".into(), roll_count: 0,
            current_mark: mark, spot: 265.0, sigma: 0.25,
        }).collect()
    }

    fn live_like_cfg() -> ManagementConfig {
        ManagementConfig {
            credit_target_pct: 0.0, roll_before_dte: 0, profit_target_pct: 0.10,
            stop_loss_pct: 5.0, max_portfolio_delta_pct: 0.0, max_risk_per_symbol_pct: 0.0,
            roll_trigger_pct: 0.0, ..cfg()
        }
    }

    fn day(s: &str) -> chrono::NaiveDate { chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap() }

    #[test]
    fn losing_fly_is_not_a_profit_take_even_when_a_wing_collapses() {
        // Actual exit prices from 2026-12-14: structure cost 6.46 to close vs 6.13
        // credit (a loss). The old per-leg check called this a profit target.
        // The live bot reprices legs with tick-realised vol, typically far below
        // implied; at 5% the 273C wing models at ~0 → "profit target".
        let legs: Vec<_> = iwm_fly([3.41, 0.69, 4.51, 0.77]).into_iter()
            .map(|l| ManagedPosition { sigma: 0.05, ..l }).collect();
        let per_leg = manage_open_positions(&legs, &live_like_cfg(), 100_000.0, day("2026-12-14"));
        assert!(per_leg.iter().any(|a| matches!(a, ManagementAction::ProfitTake { .. })),
            "precondition: the old per-leg path misfires on this structure");
        let actions = manage_structure(&legs, &live_like_cfg(), 100_000.0, day("2026-12-14"));
        assert!(actions.iter().all(|a| matches!(a, ManagementAction::Hold)), "{actions:?}");
    }

    #[test]
    fn structure_profit_target_uses_net_value() {
        // Close cost 0.50 vs credit 6.13 → +5.63, over half the 6.13 max gain.
        let legs = iwm_fly([0.40, 0.00, 0.10, 0.00]);
        let actions = manage_structure(&legs, &live_like_cfg(), 100_000.0, day("2026-12-24"));
        assert!(actions.iter().any(|a| matches!(a,
            ManagementAction::ProfitTake { deferrable: true, reason, .. } if reason.contains("+$563"))), "{actions:?}");
    }

    #[test]
    fn structure_stop_loss_uses_net_value() {
        // Max loss is 15 − 6.13 = 8.87; the stop sits at half of it (4.435).
        // Close cost 10.0 → −3.87: hold. Close cost 11.0 → −4.87: stop.
        let held = manage_structure(&iwm_fly([6.0, 0.0, 4.0, 0.0]), &live_like_cfg(), 100_000.0, day("2026-12-15"));
        assert!(held.iter().all(|a| matches!(a, ManagementAction::Hold)), "{held:?}");
        let stopped = manage_structure(&iwm_fly([7.0, 0.0, 4.0, 0.0]), &live_like_cfg(), 100_000.0, day("2026-12-15"));
        assert!(stopped.iter().any(|a| matches!(a,
            ManagementAction::DefensiveClose { reason, .. } if reason.contains("-$487"))), "{stopped:?}");
    }

    /// One leg of a structure; `qty` signed, `strike_code` like "C00613000".
    fn leg(root: &str, expiry: &str, strike_code: &str, qty: f64, entry: f64, mark: f64) -> ManagedPosition {
        let yymmdd = format!("{}{}{}", &expiry[2..4], &expiry[5..7], &expiry[8..10]);
        ManagedPosition {
            symbol: root.into(), occ_symbol: Some(format!("{root}{yymmdd}{strike_code}")), qty,
            entry_premium: Some(entry), expires_at: Some(expiry.into()),
            entry_date: "2026-12-15T16:41:14Z".into(), roll_count: 0,
            current_mark: mark, spot: 600.0, sigma: 0.2,
        }
    }

    /// QQQ short iron butterfly opened off-center on 2026-12-15 (spot ≈ 633):
    /// short 613 C/P, long 622C / 600P, credit 8.79.
    fn qqq_fly(marks: [f64; 4]) -> Vec<ManagedPosition> {
        let e = "2026-12-28";
        vec![leg("QQQ", e, "C00613000", -1.0, 26.62, marks[0]), leg("QQQ", e, "C00622000", 1.0, 20.24, marks[1]),
             leg("QQQ", e, "P00613000", -1.0, 6.47, marks[2]), leg("QQQ", e, "P00600000", 1.0, 4.06, marks[3])]
    }

    /// AAPL long iron butterfly opened 2026-12-16, 2 lots: long 325 C/P,
    /// short 340C / 310P, debit 10.49.
    fn aapl_long_fly(marks: [f64; 4]) -> Vec<ManagedPosition> {
        let e = "2026-12-31";
        vec![leg("AAPL", e, "C00325000", 2.0, 7.75, marks[0]), leg("AAPL", e, "C00340000", -2.0, 1.79, marks[1]),
             leg("AAPL", e, "P00325000", 2.0, 6.60, marks[2]), leg("AAPL", e, "P00310000", -2.0, 2.07, marks[3])]
    }

    fn close(a: f64, b: f64) -> bool { (a - b).abs() < 1e-9 }

    #[test]
    fn risk_profile_includes_entry_premium_and_wing_widths() {
        let iwm = risk_profile(&iwm_fly([0.0; 4])).unwrap();
        assert!(close(iwm.max_gain, 6.13) && close(iwm.max_loss, 15.0 - 6.13), "{iwm:?}");
        // Off-center fly: only the 13-wide put wing can lose.
        let qqq = risk_profile(&qqq_fly([0.0; 4])).unwrap();
        assert!(close(qqq.max_gain, 8.79) && close(qqq.max_loss, 13.0 - 8.79), "{qqq:?}");
        // Debit structure, 2 lots: gain (15 − 10.49) × 2, loss 10.49 × 2.
        let aapl = risk_profile(&aapl_long_fly([0.0; 4])).unwrap();
        assert!(close(aapl.max_gain, 4.51 * 2.0) && close(aapl.max_loss, 10.49 * 2.0), "{aapl:?}");
    }

    #[test]
    fn risk_profile_refuses_uncapped_or_mixed_expiry_structures() {
        // Ratio spread: one long call against two short calls → unbounded loss.
        let ratio = vec![leg("SPY", "2026-12-28", "C00700000", 1.0, 5.0, 5.0),
                         leg("SPY", "2026-12-28", "C00710000", -2.0, 2.0, 2.0)];
        assert_eq!(risk_profile(&ratio), None);
        assert_eq!(exit_plan(&ratio, &cfg()), ExitPlan::CreditMultiple);
        let calendar = vec![leg("SPY", "2026-12-28", "C00700000", -1.0, 5.0, 5.0),
                            leg("SPY", "2027-01-15", "C00700000", 1.0, 7.0, 7.0)];
        assert_eq!(risk_profile(&calendar), None);
        let mut unpriced = iwm_fly([0.0; 4]);
        unpriced[1].entry_premium = None;
        assert_eq!(risk_profile(&unpriced), None);
    }

    #[test]
    fn off_center_fly_reaches_its_stop_where_the_credit_multiple_never_could() {
        // QQQ at 590 near expiry: the structure costs its full 13-wide put wing.
        let worst = qqq_fly([0.0, 0.0, 23.0, 10.0]);
        let legacy = ManagementConfig { structure_profit_pct: 0.0, structure_stop_pct: 0.0, ..live_like_cfg() };
        // Only the credit-multiple rules would apply if the payoff were not capped:
        // 13 / 8.79 = 148% of credit, far below the live 500% stop.
        let legacy_ratio = 13.0 / 8.79;
        assert!(legacy_ratio < legacy.stop_loss_pct);
        let actions = manage_structure(&worst, &live_like_cfg(), 100_000.0, day("2026-12-24"));
        assert!(actions.iter().any(|a| matches!(a,
            ManagementAction::DefensiveClose { reason, .. } if reason.contains("100% of max loss"))), "{actions:?}");
    }

    #[test]
    fn long_butterfly_takes_profit_on_a_fraction_of_max_gain() {
        // Structure worth 13.80 vs 10.49 paid: +3.31 a lot, 73% of the 4.51 max gain.
        let legs = aapl_long_fly([15.5, 2.0, 0.3, 0.0]);
        let actions = manage_structure(&legs, &live_like_cfg(), 100_000.0, day("2026-12-22"));
        assert!(actions.iter().any(|a| matches!(a,
            ManagementAction::ProfitTake { deferrable: true, reason, .. } if reason.contains("+$662"))), "{actions:?}");
        // The credit-multiple rule would still hold here (68% of the debit
        // "remaining" vs a 10% target), and it needs the structure worth 1.9x the
        // debit, which is more than the 15-wide wings can ever pay.
        assert!(1.0 - 3.31 / 10.49 > live_like_cfg().profit_target_pct);
        // Losing 40% of the debit stays below the 50%-of-max-loss stop.
        let down = manage_structure(&aapl_long_fly([6.0, 1.5, 2.0, 0.2]), &live_like_cfg(), 100_000.0, day("2026-12-22"));
        assert!(down.iter().all(|a| matches!(a, ManagementAction::Hold)), "{down:?}");
    }

    #[test]
    fn exit_plan_describes_levels_and_flags_expiry_only_positions() {
        let plan = exit_plan(&iwm_fly([0.0; 4]), &live_like_cfg());
        assert_eq!(plan.to_string(), "take profit +$306 of max gain $613, stop -$444 of max loss $887");
        assert!(plan.has_pnl_exit());
        let off = ManagementConfig { structure_profit_pct: 0.0, structure_stop_pct: 0.0, ..live_like_cfg() };
        assert!(!exit_plan(&iwm_fly([0.0; 4]), &off).has_pnl_exit());
        assert_eq!(exit_plan(&iwm_fly([0.0; 4])[..1], &off), ExitPlan::SingleLeg);
    }

    /// Alpaca's calendar for late December 2026: Christmas Friday closed.
    fn december_2026() -> std::sync::Arc<crate::market_data::trading_calendar::TradingCalendar> {
        let open = ["2026-12-21", "2026-12-22", "2026-12-23", "2026-12-24",
                    "2026-12-28", "2026-12-29", "2026-12-30", "2026-12-31"];
        std::sync::Arc::new(crate::market_data::trading_calendar::TradingCalendar::from_days(
            open.map(day), day("2026-12-21"), day("2026-12-31")))
    }

    fn expiry_close(actions: &[ManagementAction]) -> bool {
        actions.iter().any(|a| matches!(a, ManagementAction::ProfitTake { deferrable: false, reason, .. }
            if reason.contains("last trading day before expiry")))
    }

    #[test]
    fn monday_expiry_after_christmas_closes_on_thursday_the_24th() {
        let cfg = ManagementConfig { calendar: december_2026(), ..live_like_cfg() };
        // Healthy marks, inside both P&L exits: only the expiry rule can act.
        let legs = qqq_fly([22.0, 15.0, 4.0, 1.5]);
        assert!(!expiry_close(&manage_structure(&legs, &cfg, 100_000.0, day("2026-12-23"))));
        assert!(expiry_close(&manage_structure(&legs, &cfg, 100_000.0, day("2026-12-24"))));
        // Without holiday data the bot would wait for the Friday holiday, then
        // find itself on expiry morning.
        let weekdays = live_like_cfg();
        assert!(!expiry_close(&manage_structure(&legs, &weekdays, 100_000.0, day("2026-12-24"))));
    }

    #[test]
    fn thursday_expiry_closes_on_wednesday() {
        let cfg = ManagementConfig { calendar: december_2026(), ..live_like_cfg() };
        let legs = aapl_long_fly([8.0, 2.0, 6.0, 2.0]);
        assert!(!expiry_close(&manage_structure(&legs, &cfg, 100_000.0, day("2026-12-29"))));
        assert!(expiry_close(&manage_structure(&legs, &cfg, 100_000.0, day("2026-12-30"))));
    }

    #[test]
    fn validate_rejects_unreachable_structure_exits() {
        assert!(cfg().validate().is_ok());
        for (profit, stop) in [(1.0, 0.5), (0.5, 5.0), (-0.1, 0.5), (0.5, f64::NAN), (0.0, 0.0)] {
            let c = ManagementConfig { structure_profit_pct: profit, structure_stop_pct: stop, ..cfg() };
            assert!(c.validate().is_err(), "{profit} / {stop} should be rejected");
        }
        let one_sided = ManagementConfig { structure_profit_pct: 0.0, ..cfg() };
        assert!(one_sided.validate().is_ok());
    }

    #[test]
    fn missing_mark_skips_pnl_but_keeps_expiry_close() {
        let legs = iwm_fly([0.40, f64::NAN, 0.10, 0.00]);
        let held = manage_structure(&legs, &live_like_cfg(), 100_000.0, day("2026-12-24"));
        assert!(held.iter().all(|a| matches!(a, ManagementAction::Hold)), "{held:?}");
        let expiring = manage_structure(&legs, &live_like_cfg(), 100_000.0, day("2026-12-27"));
        assert!(expiring.iter().any(|a| matches!(a, ManagementAction::ProfitTake { deferrable: false, .. })), "{expiring:?}");
    }

    fn short_put(symbol: &str, strike: f64, spot: f64, premium: f64, dte: i64) -> ManagedPosition {
        use chrono::Duration;
        let exp = (chrono::Utc::now().date_naive() + Duration::days(dte))
            .format("%Y-%m-%d").to_string();
        // Build a compact OCC symbol
        let yy = &exp[2..4]; let mm = &exp[5..7]; let dd = &exp[8..10];
        let strike_raw = (strike * 1000.0) as u64;
        let occ = format!("{}{}{}{}P{:08}", symbol, yy, mm, dd, strike_raw);
        ManagedPosition {
            symbol:        symbol.to_string(),
            occ_symbol:    Some(occ),
            qty:           -1.0,
            entry_premium: Some(premium),
            expires_at:    Some(exp),
            entry_date:    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            roll_count:    0,
            current_mark:  premium,
            spot,
            sigma:         0.25,
        }
    }

    fn cfg() -> ManagementConfig {
        ManagementConfig {
            credit_target_pct:       0.50,
            roll_before_dte:         21,
            max_rolls:               2,
            roll_dte_days:           30,
            risk_free_rate:          0.045,
            profit_target_pct:       0.25,
            stop_loss_pct:           2.0,
            max_position_days:       45,
            itm_proximity_pct:       0.03,
            roll_trigger_pct:        0.05,
            block_long_premium:      true,
            max_portfolio_delta_pct: 0.003,
            protected_equity:        HashSet::new(),
            max_risk_per_symbol_pct: 0.06,
            structure_profit_pct:    0.50,
            structure_stop_pct:      0.50,
            calendar:                Default::default(),
        }
    }

    #[test]
    fn dollar_delta_alert_checks_equity_and_includes_exit_candidates() {
        let today=chrono::Utc::now().date_naive();
        let mut pos=short_put("AAPL",100.0,100.0,3.0,30);
        pos.qty=1.0; // Force-close candidates must still contribute exposure.
        let actions=manage_open_positions(&[pos.clone()],&cfg(),100_000.0,today);
        assert!(actions.iter().any(|a| matches!(a,ManagementAction::DeltaAlert {portfolio_delta,..} if portfolio_delta.abs()>300.0)));
        let mut config=cfg();config.max_portfolio_delta_pct=1.0;
        assert!(!manage_open_positions(&[pos],&config,100_000.0,today).iter().any(|a|matches!(a,ManagementAction::DeltaAlert {..})));
    }

    #[test]
    fn hold_healthy_short_put() {
        // credit_target_pct=0.50, so the position should trigger ProfitTake not Hold
        // when BSM reprices it near zero.  Verify we get at least one non-Hold action
        // for the healthy short put (ProfitTake is the correct outcome at 30 DTE deep OTM).
        // Equity is set well above the concentration cap ($150k notional / 6% = $2.5M
        // cap trigger) so this test isolates profit-take/DTE logic from the
        // concentration guard, which is covered separately.
        let pos = short_put("AAPL", 150.0, 180.0, 3.0, 30);
        let actions = manage_open_positions(&[pos], &cfg(), 500_000.0, chrono::Utc::now().date_naive());
        // DeltaAlert will always be in the list; we want to confirm no ForceCloseLong/DefensiveClose
        assert!(!actions.iter().any(|a| matches!(a, ManagementAction::ForceCloseLong { .. })));
        assert!(!actions.iter().any(|a| matches!(a, ManagementAction::DefensiveClose { .. })));
    }

    #[test]
    fn only_profit_target_exits_are_min_hold_deferrable() {
        let today = chrono::Utc::now().date_naive();
        // Deep OTM at 30 DTE: credit target reached → deferrable profit take.
        let actions = manage_open_positions(&[short_put("AAPL", 150.0, 180.0, 3.0, 30)], &cfg(), 500_000.0, today);
        assert!(actions.iter().any(|a| matches!(a, ManagementAction::ProfitTake { deferrable: true, .. })));
        // Expiring today: expiry-driven close must never wait out a minimum hold.
        let actions = manage_open_positions(&[short_put("AAPL", 150.0, 180.0, 3.0, 0)], &cfg(), 500_000.0, today);
        assert!(actions.iter().any(|a| matches!(a, ManagementAction::ProfitTake { deferrable: false, .. })));
        assert!(!actions.iter().any(|a| matches!(a, ManagementAction::ProfitTake { deferrable: true, .. })));
    }

    #[test]
    fn force_close_unhedged_long() {
        let mut pos = short_put("AAPL", 150.0, 180.0, 3.0, 30);
        pos.qty = 1.0; // long, unhedged
        let actions = manage_open_positions(&[pos.clone()], &cfg(), 100_000.0, chrono::Utc::now().date_naive());
        assert!(actions.iter().any(|a| matches!(a, ManagementAction::ForceCloseLong { .. })));
    }

    #[test]
    fn long_wing_of_spread_not_force_closed() {
        // Short put + long put lower strike — long should not be force-closed
        let short = short_put("AAPL", 150.0, 180.0, 3.0, 30);
        let mut long_wing = short_put("AAPL", 140.0, 180.0, 1.0, 30);
        long_wing.qty = 1.0;
        // Give the long the same expiry month as the short
        let long_occ = long_wing.occ_symbol.clone().unwrap();
        // Same root + expiry → is_hedge = true
        let actions = manage_open_positions(&[short, long_wing], &cfg(), 100_000.0, chrono::Utc::now().date_naive());
        assert!(!actions.iter().any(|a| matches!(a, ManagementAction::ForceCloseLong { .. })));
        let _ = long_occ; // silence unused warning
    }

    #[test]
    fn block_long_premium_false_does_not_close_long() {
        let mut pos = short_put("AAPL", 150.0, 180.0, 3.0, 30);
        pos.qty = 1.0;
        let mut c = cfg();
        c.block_long_premium = false;
        let actions = manage_open_positions(&[pos], &c, 100_000.0, chrono::Utc::now().date_naive());
        assert!(!actions.iter().any(|a| matches!(a, ManagementAction::ForceCloseLong { .. })));
    }
}
