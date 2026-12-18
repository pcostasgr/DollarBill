// Market beta estimates for beta-weighting portfolio delta.

use crate::market_data::csv_loader::HistoricalDay;
use std::collections::HashMap;

/// Fewest overlapping daily returns accepted for a beta estimate.
pub const MIN_BETA_OBSERVATIONS: usize = 60;

/// OLS beta of `asset` daily log returns on `market` daily log returns over the
/// most recent `window` returns. Closes are matched by calendar date (the first
/// 10 characters of the date, so timezone suffixes are ignored); a return is
/// used only when both series have closes on the same two consecutive common
/// dates. Inputs may be in any order. Returns `None` with fewer than
/// [`MIN_BETA_OBSERVATIONS`] returns, a flat market, or non-finite results.
pub fn estimate_beta(asset: &[HistoricalDay], market: &[HistoricalDay], window: usize) -> Option<f64> {
    let day = |d: &HistoricalDay| d.date.get(..10).unwrap_or(&d.date).to_string();
    let market_close: HashMap<String, f64> = market.iter().map(|d| (day(d), d.close)).collect();
    let mut joint: Vec<(String, f64, f64)> = asset.iter()
        .filter_map(|d| market_close.get(&day(d)).map(|&m| (day(d), d.close, m)))
        .filter(|(_, a, m)| a.is_finite() && *a > 0.0 && m.is_finite() && *m > 0.0)
        .collect();
    joint.sort_by(|x, y| x.0.cmp(&y.0));
    joint.dedup_by(|x, y| x.0 == y.0);

    let returns: Vec<(f64, f64)> = joint.windows(2)
        .map(|w| ((w[1].1 / w[0].1).ln(), (w[1].2 / w[0].2).ln()))
        .collect();
    let recent = &returns[returns.len().saturating_sub(window)..];
    if recent.len() < MIN_BETA_OBSERVATIONS {
        return None;
    }
    let n = recent.len() as f64;
    let mean_a = recent.iter().map(|r| r.0).sum::<f64>() / n;
    let mean_m = recent.iter().map(|r| r.1).sum::<f64>() / n;
    let cov: f64 = recent.iter().map(|r| (r.0 - mean_a) * (r.1 - mean_m)).sum();
    let var: f64 = recent.iter().map(|r| (r.1 - mean_m).powi(2)).sum();
    let beta = cov / var;
    (var > 0.0 && beta.is_finite()).then_some(beta)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn series(closes: &[f64]) -> Vec<HistoricalDay> {
        closes.iter().enumerate().map(|(i, &close)| HistoricalDay {
            date: format!("2026-{:02}-{:02} 00:00:00-04:00", 1 + i / 28, 1 + i % 28),
            close,
        }).collect()
    }

    /// Market path with varied daily moves, and an asset whose log return is
    /// exactly `beta` times the market's.
    fn paths(n: usize, beta: f64) -> (Vec<f64>, Vec<f64>) {
        let mut m = vec![100.0];
        for i in 1..n {
            let r = 0.01 * ((i * 7 % 11) as f64 - 5.0) / 5.0;
            m.push(m[i - 1] * r.exp());
        }
        let a = m.iter().map(|x| 50.0 * (x / 100.0f64).powf(beta)).collect();
        (a, m)
    }

    #[test]
    fn recovers_known_beta() {
        let (a, m) = paths(200, 1.7);
        let beta = estimate_beta(&series(&a), &series(&m), 252).unwrap();
        assert!((beta - 1.7).abs() < 1e-9, "beta {}", beta);
    }

    #[test]
    fn negative_beta_and_order_independent() {
        let (a, m) = paths(200, -0.4);
        let (mut a, mut m) = (series(&a), series(&m));
        a.reverse(); // newest-first, as load_csv_closes returns
        m.reverse();
        let beta = estimate_beta(&a, &m, 252).unwrap();
        assert!((beta + 0.4).abs() < 1e-9, "beta {}", beta);
    }

    #[test]
    fn window_uses_most_recent_returns() {
        // Beta 3 for the old half, 0.5 for the recent 100 returns.
        let (_, m) = paths(201, 1.0);
        let mut a = vec![50.0];
        for i in 1..m.len() {
            let b = if i <= 100 { 3.0 } else { 0.5 };
            a.push(a[i - 1] * (m[i] / m[i - 1]).powf(b));
        }
        let beta = estimate_beta(&series(&a), &series(&m), 100).unwrap();
        assert!((beta - 0.5).abs() < 1e-9, "beta {}", beta);
    }

    #[test]
    fn rejects_short_or_flat_history() {
        let (a, m) = paths(MIN_BETA_OBSERVATIONS, 1.0); // one return short
        assert!(estimate_beta(&series(&a), &series(&m), 252).is_none());
        let flat = vec![100.0; 200];
        assert!(estimate_beta(&series(&flat), &series(&flat), 252).is_none());
    }

    #[test]
    fn only_common_dates_count() {
        let (a, m) = paths(200, 1.2);
        let market = series(&m);
        // Asset dates shifted so none match the market's.
        let asset: Vec<HistoricalDay> = series(&a).into_iter()
            .map(|d| HistoricalDay { date: d.date.replacen("2026", "2025", 1), close: d.close })
            .collect();
        assert!(estimate_beta(&asset, &market, 252).is_none());
    }
}
