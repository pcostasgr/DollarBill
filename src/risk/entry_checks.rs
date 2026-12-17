//! Last check on a resolved multi-leg order against live spot, independent of
//! the strategy that built it.
//!
//! Strategies and contract lookup can each go wrong in ways the other cannot
//! see: on 2026-12-15 the bot sold a QQQ butterfly centered at 613 with QQQ
//! near 633, with wings of 13 and 9. This check looks only at the final legs
//! and the current spot, so it catches such orders whatever produced them.
use crate::alpaca::occ::parse_occ;

/// `config/trading_bot_config.json` → `bot_runtime.entry_checks`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct EntryCheckConfig {
    /// Max distance of a butterfly/straddle body from spot, as a fraction of spot.
    pub max_body_drift_pct: f64,
    /// Max mismatch of each wing against the requested width, and of the two
    /// wings against each other, as a fraction.
    pub max_wing_mismatch_pct: f64,
}

impl Default for EntryCheckConfig {
    fn default() -> Self {
        Self { max_body_drift_pct: 0.015, max_wing_mismatch_pct: 0.40 }
    }
}

impl EntryCheckConfig {
    pub fn validate(&self) -> Result<(), String> {
        for (name, v) in [("max_body_drift_pct", self.max_body_drift_pct),
                          ("max_wing_mismatch_pct", self.max_wing_mismatch_pct)] {
            if !(v.is_finite() && v > 0.0) {
                return Err(format!("entry_checks.{name} = {v}: must be a positive fraction"));
            }
        }
        Ok(())
    }
}

/// One resolved order leg: OCC symbol and whether it is bought.
pub struct EntryLeg<'a> {
    pub occ_symbol: &'a str,
    pub buy: bool,
}

/// Refuse a multi-leg order whose structure does not fit the current spot.
///
/// - A call and a put sharing a strike form a body (butterfly or straddle):
///   the body must sit within `max_body_drift_pct` of spot. Butterfly wings
///   must each be within `max_wing_mismatch_pct` of `requested_wing` (when the
///   signal gives one) and of each other.
/// - Without a body (condors, spreads), every short leg must be out of the
///   money: short calls above spot, short puts below.
///
/// Single legs pass through; they have their own ITM guard.
pub fn check_entry_against_spot(
    legs: &[EntryLeg<'_>], spot: f64, requested_wing: Option<f64>, cfg: &EntryCheckConfig,
) -> Result<(), String> {
    if legs.len() < 2 { return Ok(()); }
    if !(spot.is_finite() && spot > 0.0) { return Err(format!("no valid spot ({spot})")); }
    let mut parsed = Vec::with_capacity(legs.len());
    for leg in legs {
        let occ = parse_occ(leg.occ_symbol).ok_or_else(|| format!("invalid OCC {}", leg.occ_symbol))?;
        parsed.push((occ.is_call, occ.strike, leg.buy));
    }
    let body = parsed.iter().filter(|(is_call, ..)| *is_call)
        .map(|&(_, k, buy)| (k, buy))
        .find(|&(k, buy)| parsed.iter().any(|&(c, k2, b2)| !c && k2 == k && b2 == buy));

    let Some((body, body_bought)) = body else {
        for &(is_call, k, buy) in &parsed {
            if !buy && ((is_call && k <= spot) || (!is_call && k >= spot)) {
                return Err(format!("short {} {:.2} is in the money with spot {:.2}",
                    if is_call { "call" } else { "put" }, k, spot));
            }
        }
        return Ok(());
    };

    let drift = (body - spot).abs() / spot;
    if drift > cfg.max_body_drift_pct {
        return Err(format!("body {:.2} is {:.1}% from spot {:.2} (max {:.1}%)",
            body, drift * 100.0, spot, cfg.max_body_drift_pct * 100.0));
    }
    // Wings: the opposite-side legs beyond the body.
    let upper = parsed.iter().filter(|&&(c, k, b)| c && k > body && b != body_bought).map(|p| p.1 - body).next();
    let lower = parsed.iter().filter(|&&(c, k, b)| !c && k < body && b != body_bought).map(|p| body - p.1).next();
    let (up, down) = match (upper, lower) {
        (None, None) => return Ok(()), // straddle
        (Some(u), Some(d)) => (u, d),
        _ => return Err(format!("body {body:.2} has only one wing")),
    };
    let tol = cfg.max_wing_mismatch_pct;
    if up.max(down) / up.min(down) > 1.0 + tol {
        return Err(format!("wings {up:.2} above / {down:.2} below differ by more than {:.0}%", tol * 100.0));
    }
    if let Some(want) = requested_wing.filter(|w| w.is_finite() && *w > 0.0) {
        for (side, got) in [("upper", up), ("lower", down)] {
            if (got - want).abs() / want > tol {
                return Err(format!("{side} wing {got:.2} is more than {:.0}% off the requested {want:.2}",
                    tol * 100.0));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(legs: &[(&str, bool)], spot: f64, wing: Option<f64>) -> Result<(), String> {
        let legs: Vec<_> = legs.iter().map(|&(s, buy)| EntryLeg { occ_symbol: s, buy }).collect();
        check_entry_against_spot(&legs, spot, wing, &EntryCheckConfig::default())
    }

    #[test]
    fn refuses_the_off_center_flies_of_2026_12_15() {
        // QQQ: body 613 with spot ≈ 633 (implied by the 26.62 / 6.47 fills).
        let qqq = [("QQQ261228C00613000", false), ("QQQ261228P00613000", false),
                   ("QQQ261228C00622000", true), ("QQQ261228P00600000", true)];
        let err = check(&qqq, 633.0, None).unwrap_err();
        assert!(err.contains("613.00 is 3.2% from spot"), "{err}");
        // SPY: body 672 with spot ≈ 693.
        let spy = [("SPY261228C00672000", false), ("SPY261228P00672000", false),
                   ("SPY261228C00679000", true), ("SPY261228P00660000", true)];
        assert!(check(&spy, 693.0, None).unwrap_err().contains("from spot"));
    }

    #[test]
    fn refuses_lopsided_or_wrong_width_wings_even_when_centered() {
        // QQQ's 9 / 13 wings recentered on spot: 44% apart.
        let lopsided = [("QQQ261228C00633000", false), ("QQQ261228P00633000", false),
                        ("QQQ261228C00642000", true), ("QQQ261228P00620000", true)];
        assert!(check(&lopsided, 633.0, None).unwrap_err().contains("differ"));
        // Symmetric 10-wide wings when 31.65 (5% of 633) was requested.
        let narrow = [("QQQ261228C00633000", false), ("QQQ261228P00633000", false),
                      ("QQQ261228C00643000", true), ("QQQ261228P00623000", true)];
        assert!(check(&narrow, 633.0, None).is_ok());
        assert!(check(&narrow, 633.0, Some(31.65)).unwrap_err().contains("requested"));
    }

    #[test]
    fn accepts_the_centered_long_fly_of_2026_12_16() {
        // AAPL long 325 C/P, short 340C / 310P; spot ≈ 326, 5% wing ≈ 16.3.
        let aapl = [("AAPL261231C00325000", true), ("AAPL261231P00325000", true),
                    ("AAPL261231C00340000", false), ("AAPL261231P00310000", false)];
        assert_eq!(check(&aapl, 326.15, Some(16.3)), Ok(()));
    }

    #[test]
    fn straddles_check_the_body_only() {
        let straddle = [("SPY261228C00700000", false), ("SPY261228P00700000", false)];
        assert!(check(&straddle, 701.0, None).is_ok());
        assert!(check(&straddle, 685.0, None).unwrap_err().contains("2.2% from spot"));
    }

    #[test]
    fn bodyless_structures_need_every_short_leg_out_of_the_money() {
        let condor = [("IWM261228C00270000", false), ("IWM261228C00275000", true),
                      ("IWM261228P00250000", false), ("IWM261228P00245000", true)];
        assert!(check(&condor, 260.0, None).is_ok());
        let err = check(&condor, 272.0, None).unwrap_err();
        assert!(err.contains("short call 270.00"), "{err}");
        let put_spread = [("IWM261228P00250000", false), ("IWM261228P00245000", true)];
        assert!(check(&put_spread, 249.0, None).unwrap_err().contains("short put"));
        // A long leg in the money is fine.
        let debit = [("IWM261228P00265000", true), ("IWM261228P00255000", false)];
        assert!(check(&debit, 260.0, None).is_ok());
    }

    #[test]
    fn single_legs_pass_and_bad_inputs_fail() {
        assert!(check(&[("IWM261228P00265000", false)], 260.0, None).is_ok());
        let pair = [("IWM261228C00270000", false), ("IWM261228C00275000", true)];
        assert!(check(&pair, f64::NAN, None).is_err());
        assert!(check(&[("IWM", false), ("IWM261228C00275000", true)], 260.0, None).is_err());
        assert!(EntryCheckConfig::default().validate().is_ok());
        assert!(EntryCheckConfig { max_body_drift_pct: 0.0, ..Default::default() }.validate().is_err());
    }
}
