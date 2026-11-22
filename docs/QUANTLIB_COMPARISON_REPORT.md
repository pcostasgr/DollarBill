# DollarBill vs QuantLib 1.41: Accuracy and Speed Report

Date: 2026-11-22 | DollarBill v0.1.3 (release build) | QuantLib 1.41 (Python bindings)

## Summary

DollarBill is accurate enough for trading use and far faster than QuantLib on BSM and Heston. It is slightly slower on American binomial pricing. One real accuracy defect was found: a hand-rolled normal CDF.

| Model | Accuracy vs QuantLib | Speed vs QuantLib |
|---|---|---|
| European BSM + greeks | Price max abs 1.6e-5, gamma/vega at machine precision | ~320x faster (170 ns vs 54.5 us per option) |
| American binomial (100 steps) | Equal or better than QL CRR vs FD reference | ~1.4x slower (311 us vs 220 us per option) |
| Heston European call | Mean abs 2e-7, worst 5e-5 | ~27x faster (40 us vs 1.09 ms per call) |

## Method

- Seeded random cases at S=100, strikes 70-130% of spot, 2-730 days, rates 0-6%, vols 8-90%, dividend yields 0-4%.
- Cases: 3,000 BSM (call and put), 300 American (call and put, 100 steps), 400 Heston (random parameters, including non-Feller).
- Rust side: `examples/quantlib_bench.rs` (best-of-N timing). QuantLib side: `scripts/quantlib_compare.py`.
- QuantLib timing includes Python overhead and per-case object construction, so the speed ratios are an upper bound.
- References: QuantLib `AnalyticEuropeanEngine`, `BinomialVanillaEngine` (CRR), `FdBlackScholesVanillaEngine` (1000x1000), `AnalyticHestonEngine` (default and tight tolerance).

## 1. European BSM (3,000 cases, call and put, with dividend yield)

| Metric | Max abs error | Max rel error |
|---|---|---|
| Price | 1.6e-5 | 9e-4 (tiny OTM prices) |
| Delta | 7.5e-8 | 6e-5 |
| Gamma | 9e-16 | 4e-14 |
| Vega | 1.3e-13 | 2e-13 |
| Theta | 6.7e-7 | 9e-5 |
| Rho | 1.8e-5 | 5e-4 |

- Conventions match (theta per year, vega and rho per 1.00). No sign or unit mismatches.
- Speed: 1.02 ms for 6,000 priced options with greeks (170 ns each), against 327 ms for QuantLib (54.5 us each).
- **Defect:** `norm_cdf_abst` in `src/models/bs_mod.rs` uses the Abramowitz-Stegun 26.2.17 polynomial, accurate to only about 7.5e-8. This explains the price, delta, theta and rho errors. Gamma and vega depend only on the pdf, so they are exact. The error is about $1.6e-5 per $100 spot. It is harmless for trading but visible, and would amplify in implied-vol inversion on deep OTM options.

## 2. American binomial (300 cases, 100 steps)

| Comparison | Mean abs error | Max abs error |
|---|---|---|
| Rust vs QL CRR (same steps) | ~0.01 | 0.32 |
| Rust vs QL FD reference | 0.020 | 0.08 |
| QL CRR vs QL FD reference | 0.025 | 0.25 |

- The Rust vs QuantLib CRR gap is not a bug. QuantLib's CRR approximates the up-probability from the drift, while Rust uses the exact risk-neutral probability.
- Rust is slightly more accurate than QuantLib's tree at 100 steps. Both carry roughly 0.1-1% noise at this step count, which matters near thresholds.
- Speed: 186.5 ms for 600 options (311 us each) against QuantLib's CRR at 132 ms (220 us each), so Rust is about 1.4x slower. QuantLib's FD engine took 37 s for the same options (62 ms each), so it is not a practical reference for bulk pricing.
- **Cause of slowness:** `binomial_tree` in `src/models/american.rs` calls `u.powi(i) * d.powi(step-i)` at every node, which is O(n^2) powi calls. A precomputed price ladder would make Rust several times faster than QuantLib.

## 3. Heston European call (400 cases)

| Comparison | Mean abs | Max abs | p99 rel |
|---|---|---|---|
| Rust vs QL default | 2.2e-7 | 5.0e-5 | 4e-8 |
| Rust vs QL tight | 2.2e-7 | 5.0e-5 | 4e-8 |
| QL default vs QL tight | 6e-11 | 1.9e-8 | 5e-13 |

- Worst case: low kappa (0.36), high vol-of-vol (0.92), long maturity (1.3y), deep ITM (K=70.84). Rust 31.69889 vs QL 31.69894. This is Gauss-Laguerre truncation error and is negligible for trading.
- Speed: 15.95 ms for 400 calls (40 us each) against QuantLib's 436 ms (1.09 ms each), about 27x faster.
- Each Rust call rebuilds its characteristic-function cache for a single strike. Batching strikes with `HestonCfCache::price_calls` would be faster still.

## Not covered

- Heston calibration speed or accuracy. The Nov 18 server log showed degenerate fits (rmse 1e10 on 2 options), which is a guard problem and not a pricing-engine problem.
- SABR, discrete dividends, American greeks (finite differences on a noisy tree, so expect jittery gamma), implied-vol inversion, Monte Carlo.

## Recommended fixes

1. Replace the CDF polynomial with an erfc-based one. Expected result: price accuracy near 1e-12 at similar cost.
2. Precompute the stock price ladder in `binomial_tree`. Expected result: faster than QuantLib's tree.
3. Skip Heston calibration when fewer than about 10 options are available.

## Reproduce

```
pip install QuantLib
cargo build --release --example quantlib_bench
python scripts\quantlib_compare.py
```
