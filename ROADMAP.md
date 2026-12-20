# DollarBill — Roadmap

> **October 4 update:** The historical completion claims below are superseded
> for future planning by [the future-map review](docs/FUTURE_MAP_REVIEW.md).
> The first offline execution/replay milestone and its reproducible baseline
> are documented in [docs/baseline.md](docs/baseline.md). Historical strategy
> matrices require harness corrections and regeneration before certification.
> Phase 3 simulator and shared adapter work is tracked in
> [docs/execution-phase3.md](docs/execution-phase3.md), with explicit operational limitations.

**Written:** March 21, 2026 · **Updated:** December 18, 2026
**Current verification:** all-target/all-feature check and release build pass;
1,097 unit/integration executions and 11 doctests pass (counts include repeated
modules). Strict Clippy fails on 94 distinct existing diagnostics.

## Current execution milestone

- Implemented: provider-independent order/fill units, decimal accounting,
  append-only SQLite journal, replay and restart recovery.
- Implemented: deterministic partial multi-leg simulation, shared liquidity,
  accepted timeout recovery, cancellation races and explicit settlement/expiry.
- Implemented: shared strategy/risk routing and offline-tested Alpaca adapter
  contracts, with pending-order buying-power reservations.
- Verified: 21 execution tests and three repeatable scenario fixtures, including
  JSONL replay and reopened SQLite state equality.
- Remaining: broker stream/reconnection and gap recovery, account seeding,
  fees reconciliation, real-account paper acceptance and existing-bot migration.
- Remaining: historical strategy identity/chronology repairs and report
  regeneration; config validation/schema migration gates; existing Clippy backlog.

See [Phase 3](docs/execution-phase3.md) for model limits and
[baseline](docs/baseline.md) for evidence. The sections below record the earlier
development history; their phase numbering and completion claims predate the
future-map execution milestones.

## Live-service follow-ups (December 2026)

Follow-ups found while watching the first 5 minutes of the v0.1.7 service
restart (2026-12-18, 18:48–18:54 CET). The service ran cleanly over that window:
no errors, no restarts, no orders. These are cleanups and open questions, not
outages.

### 1. Portfolio delta blocking all entries — ✅ resolved (beta netting + chain-IV marks)

**Seen:** In every entry attempt, the risk gate reported
`Portfolio delta 43–52% exceeds limit 30.0%`. That blocked all new entries.
The only open book was three iron butterflies (AAPL, GOOGL, IWM; equity ≈ $64k).

**Finding 1 — the book really was directional.** Alpaca's own leg Greeks
give a gross 50.0% (the bot reported 52.3%). Two flies had moved away from
their centre strikes, so they had become directional:

| Symbol | Spot | Structure | Net Δ/unit | Units | Δ$ |
|---|---|---|---|---|---|
| AAPL | 337.11 | long 325 body, wings 310/340 | +0.236 | 2 | +$15,878 |
| GOOGL | 282.46 | short 270 body, wings 255/280 | −0.044 | 1 | −$1,251 |
| IWM | 266.76 | short 260 body, wings 250/268 | −0.281 | 2 | −$14,981 |

The gate summed |Δ$| per symbol, so the offsetting AAPL long and IWM short
added up to $32k instead of mostly cancelling.

**Fix:** the delta gate now checks beta-weighted net delta:
- `src/portfolio/beta.rs`: `estimate_beta` gives the OLS beta of daily log
  returns against SPY over the last 252 common trading days.
- The live bot estimates each traded or held symbol's beta at startup from
  `data/*_five_year.csv` and passes the map to `PortfolioManager::set_betas`.
- `RiskAnalyzer` computes the signed SPY-equivalent delta
  `beta_weighted_delta = Σ βᵢ·Δ$ᵢ`. The limit checks `netted_delta_dollars`,
  which is |beta-weighted| plus |Δ$| of any symbol without a beta (those are
  never netted).
- `max_gross_delta` (100% of equity) is kept as a backstop on the unnetted sum.
  It stops a large single-name exposure from hiding behind netting.
- The post-order DELTA HEDGE ALERT uses the same netted measure.

With 252-day betas (AAPL 0.69, GOOGL 1.34, IWM 1.19), the broker's Greeks put
the live book at ≈ −$11k SPY delta (17.5%), with gross ≈ 52%. Both are under
their limits.

**Finding 2 — the bot's own marks were noisy.** After the netting went live,
the gate reported 72% beta-weighted delta, while the broker's Greeks gave
17.5%. `marked_book` priced each leg with Black-Scholes at the symbol's
realized **tick** volatility, which swings wildly over minutes (GLD 74–174%,
META 73% → 19% between restarts). A low tick vol on AAPL prices its in-the-money
325 legs as near-certain (≈ +$62k delta). A high one on IWM flattens its fly
towards zero. Together they give ≈ 70%. The earlier 52% gross only happened to
match the broker's figure.

**Fix 2:** risk marks now use the options chain's ATM IV per symbol
(`mark_sigma` in `src/alpaca/live_bot.rs`). They use fresh chain IV first, then
chain IV up to 1 h old, and fall back to tick vol only when neither exists.
That brings the bot's leg deltas in line with the broker's. It also lets
positions be marked as soon as chain IV is cached, without waiting for tick vol
to warm up. Exit and signal logic still use their existing volatility inputs.

**Follow-ups:**
- Betas come from the bundled CSVs, whose latest bar is 2026-09-18. Refresh
  the daily data regularly, or estimate betas from live daily bars.
- Beta-weighting ignores idiosyncratic risk by design. The gross backstop and
  the per-position max-loss exits bound it. Revisit `max_gross_delta` if the
  book grows to many single names.

### 2. Quiet the "Missing portfolio mark" warning flood at startup — ✅ resolved

**Seen:** About 5,500 `WARN Portfolio marking blocks entries: Missing portfolio
mark` lines (~120/s) in the first ~45 s after each restart, one per tick of
every symbol. Chain-IV marks (item 1) cut the window to ~15 s, but it still
logged about 1,300 lines.

**Fix:** `MarkingLogState` in `src/alpaca/live_bot.rs` rate-limits the
warning. It warns once when marking starts blocking entries, again at once if
the reason changes, then every `MARK_BLOCK_REMIND_SECS` (60 s) with the blocked
time and number of suppressed repeats. It logs one `info` line when marking is
restored. Per-tick repeats go to `debug`, tagged with the symbol.

### 3. Show leg quantities for restored multi-leg positions — ✅ resolved

**Seen:** The startup listing prints `AAPL qty=0 @ $7.75 [Breakout]` for each
iron butterfly. Multi-leg records keep their quantities on `legs`, so the
top-level `qty` is 0.

**Fix:** In `run_live_bot`'s restore printout (`src/alpaca/live_bot.rs`, the
`📂 persisted position(s) restored` block), print the structure's leg count and
quantity (e.g. `AAPL 4 legs ×1 @ $7.75`) when `legs` is non-empty.

**Done:** `restored_position_line` prints `AAPL 4 legs ×2 @ $7.75 [Breakout]`,
with the unit count taken as the smallest |qty| across legs.

### 4. P&L exit grace started at process start — ✅ resolved

**Was:** `market_open_at` was set when the bot first saw the market open, so
`OPEN_MARK_GRACE_SECS` (300 s) held structure P&L exits for 5 minutes after
**every restart**, even hours into the session, a risk when restarting near
a stop level.

**Now:** the grace counts from the 09:30 ET session open, taken from the
Alpaca clock timestamp (`secs_since_session_open`, `grace_anchor`). Seen at
the bell: the full 300 s. Restart 2 minutes after the open: 180 s. Restart
later: no grace. If the timestamp is not in US Eastern time or does not
parse, the full grace applies. On the first open the bot logs either
`Market open: structure P&L exits wait Ns…` or `Market open for Ns: …no mark
grace`. Early-close days don't matter, since only the open time is used.


### 5. Replace tick-sampled volatility in signals, regime and sizing

**Seen:** The tick loop's `sigma` (`compute_historical_vol_ticks`, one sample
per `VOL_SAMPLE_SECS` = 20 s, buffer of `min_prices_for_hv` = 15 to
`max_price_buf` = 100 samples, i.e. 5–33 minutes) is wildly noisy. On
2026-12-18, GLD read 74–241% while its chain IV was 24%. META read 73%, then
19% after a restart. Item 1 fixed this for risk marks only.

**Where it still drives decisions** (`src/alpaca/live_bot.rs`):
- `RegimeDetector::detect_from_scalars(sigma, …)`: GLD at 241% is labelled
  HighVol, which changes which strategies fire and how they are weighted.
- `registry.generate_all_signals(…, sigma)`: strategy signals and confidence.
- HV-rank gate `if sigma < hv_floor`: compares minutes of tick vol against a
  percentile of **22-day daily-close** HV, so the two sides are on different
  scales.
- `rough_premium` and the daily-loss estimate (`sigma / √252`) used in sizing.
- Fallback Black-Scholes prices and `iv_at_fill` for recorded fills, plus the
  Heston `heston_start` fallback for `model_iv`.
- `managed_positions(&pos, price, sigma, …)` exit snapshots for single-leg
  positions (multi-leg structures use broker leg marks).

**Why it matters:** One noisy reading can flip the regime, pass or fail the
HV gate, and size an entry, all within the same few minutes.

**Options:**
- Use realized vol from daily closes (e.g. 20-day HV from the bundled or a live
  daily feed) for regime and the HV gate, so both sides of the gate are on the
  same scale.
- Use the chain ATM IV (as `mark_sigma` does) for pricing, premium estimates
  and `iv_at_fill`.
- If intraday realized vol is still wanted, sample over a longer window (e.g.
  5-min bars over a full session) and clamp outliers before annualizing.

**Next step:** Log tick vol, daily HV and chain IV side by side for each symbol
for a few sessions. Use that to decide which input each consumer should use,
then change them one at a time, with a backtest or replay for regime and gate
changes.

**Logging in place:** every `VOL_COMPARE_LOG_SECS` (15 min) per symbol the bot
logs a `VOLCMP` info line: tick vol (with sample count), 20-day daily HV from
live Alpaca daily bars (IEX feed, refetched every 6 h), chain ATM IV and its
age, the risk-mark vol, the HV-gate floor, and the gate result and regime
under both tick vol and daily HV. Collect with
`journalctl -u dollarbill.service | grep VOLCMP`. It changes no decisions.

**Status (2026-12-20):** the `VOLCMP` logging is deployed (restart 09:17 CET),
but the market was closed over the weekend, so no lines are logged yet.
Collection starts with the Monday 2026-12-21 session. Also check then:
portfolio theta per day and vega per vol point (d13d9c4) against Alpaca
snapshot Greeks, and the new open-time grace log line from item 4.
---

## Where We Are (September 2026)

The original 30-day sprint and all follow-on phases are complete. Phases 2–4 have been
shipped. The live bot now opens **and** closes positions, uses regime-aware sizing, filters
signals through a `RegimePipeline + AuditLog`, and has 13 safety guards from the Alpaca
activities audit.

**March 2026 sprint shipped:**
- ✅ Real IV/HV-based signals (sin(SystemTime) eliminated)
- ✅ Full OCC options order routing for all 5 strategies
- ✅ Margin calculator (Reg T, spreads, iron condor)
- ✅ Live WebSocket bot (reconnect, circuit breaker, position deduplication)
- ✅ SQLite persistence with startup reconciliation
- ✅ Portfolio manager (64 unit tests)
- ✅ Heston MC deduplicated (greeks_european shared)
- ✅ main.rs refactored into utils/demo.rs + alpaca/live_bot.rs
- ✅ docs/getting-started.md with full CLI reference
- ✅ 637 tests, zero failures

**April – July 2026 additions:**
- ✅ Position close logic: profit target (50% credit), stop loss (21-DTE rule), ITM defense
- ✅ IV rank gate: HV percentile via 1-yr CSV; `min_iv_rank` config key
- ✅ RegimeDetector + StrategyMatcher wired into live bot order pipeline
- ✅ RegimePipeline + AuditLog (kill tests 15–16)
- ✅ Portfolio Greeks Engine: vanna/volga/charm; 20-leg book ~90 µs (kill tests 12–14)
- ✅ Regime-adaptive Heston calibrator: ε-insensitive Feller, NM polish
- ✅ Backtest-vs-live gap fixes (2.1–2.6): shared guards, rolling Heston, expiry-close
- ✅ 13 safety guards from Alpaca activities audit (idempotent orders, DTE=0 gate, ET window, etc.)
- ✅ Finnhub as third spot-price connector; configurable via `spot_provider`
- ✅ Ubuntu/Linux server compatibility; cross-platform scripts
- ✅ Reporting: fill-time Greeks/IV snapshot, JSON/CSV export, paper flag
- ✅ Iron condor variants A–G: Variant F recommended (P&L-stop + slippage + 0.35 filter)
- ✅ 682 tests, zero failures

**August – September 2026 additions (Adversarial Hardening Plan):**
- ✅ `performance_matrix.json` populated from a real `dollarbill backtest --save` run across all 15 symbols; `BACKTEST_REPORT.md` added
- ✅ `src/alpaca/occ.rs`: central OCC parser (compact + padded roots) replacing brittle `nth()`/slice-index parsing that broke on GLD/QCOM/GOOGL-style symbols; proptest fuzzing (no-panic, round-trip, malformed input)
- ✅ `src/risk/position_management.rs`: shared `manage_open_positions()` used identically by `live_bot` and backtesting — profit-take/defensive-close/roll/force-close-long decisions in one place; per-symbol concentration cap (`max_risk_per_symbol_pct`, default 6%); wired into `live_bot.rs` (removed direct `PositionMonitor` use)
- ✅ `src/alpaca/live_bot.rs`: roll-imbalance guard (flattens a rolled leg if new fill qty doesn't match old leg's qty); OPASN/OPEXC assignment detection on startup via `get_account_activities()`
- ✅ `src/risk/invariants.rs`: post-fill runtime invariant checker (`assert_invariants`) — NoNakedLongPremium, NoUnprotectedEquity, MaxLossWithinLimit, DailyDrawdownWithinLimit, CircuitBreakerStaysTripped. On violation, the bot now actually flattens all open risk (`close_all_positions` + state cleanup) and sends an `Alerter::invariant_violation` email, not just a circuit-breaker flag flip
- ✅ `src/order_path.rs`: pure order-path pipeline (validate_signal → check_risk_guards → size_position → build_order → validate_occ_symbol → generate_client_order_id) with an explicit `OrderPathError` per step; documented in `ORDER_PATH.md` with the independent-review checklist answered inline; full-pipeline proptest fuzzing
- ✅ `config.rs`: `protected_equity` added to `BotRuntimeConfig` and wired into `live_bot`'s `ManagementConfig`/invariant `BotState` (previously always empty, so intentional long stock could never be marked protected)
- ✅ `src/alpaca/client.rs` mock_http_tests: local hand-rolled HTTP server proving 422/403 surface as `Err` without retry, 429 retries to success, and ambiguous connect/timeout errors are never retried (client_order_id idempotency)
- ✅ `src/streaming/mod.rs` mock WebSocket server test: proves `next_event()` recovers from an abrupt connection drop via `reconnect_with_backoff` and resumes delivering data
- ✅ `tests/integration/test_kill_switches.rs` (10 tests) and `tests/integration/test_july_replay.rs`: deterministic replay of the saved July 2026 incident activities ledger, asserting the post-fix guards prevent the original loss class (naked long premium, missed assignment liquidation, runaway concentration, drawdown breaker)
- ✅ `.github/workflows/ci.yml`: build + test + `clippy -D warnings` on every push/PR
- ✅ 748 tests, zero failures (16 ignored)

**September 19, 2026 addition:**
- ✅ `examples/personality_based_bot.rs` now calls the shared `manage_open_positions()` (same
  path as `live_bot.rs`) instead of its own inline expiry-close/force-close/SL-TP logic; added
  `PositionMeta` (entry_date/roll_count) tracked in `bot_state.json` since Alpaca's Position API
  has no entry-date field. Roll actions are close-only for now (bot doesn't yet reopen a rolled
  leg). This closed the last inline close-logic path that could drift from the shared guards.

**October 2, 2026 — `TestFiles/DollarBill_RECOMMENDED_CHANGES.md` review, all 8 findings resolved
or triaged:**
- ✅ Backtest final liquidation used `historical_data.first()` instead of `.last()` — an open
  position surviving to the end of a backtest was being closed at the **starting** price/date,
  corrupting P&L, equity curves, and Sharpe/drawdown stats. Fixed in both `run()` and
  `run_with_signals()` (`src/backtesting/engine.rs`).
- ✅ Iron condor position sizing used the distance between the two short strikes instead of the
  wider wing width (`open_iron_condor()`) — fixed to `call_width.max(put_width) - net_premium`,
  matching the already-correct (but previously unused) `margin.rs::max_loss_iron_condor()`.
- ✅ Lookahead bias: `run_with_signals()`'s custom signal callback received the **full**
  pre-computed volatility series instead of `&hist_vols[..=day_idx]` — a strategy could read
  future volatility. Found while verifying fix #6; `examples/backtest_short_options.rs`'s
  `hist_vols.last()` was silently doing exactly this.
- ✅ New `src/risk/payoff.rs`: a general payoff-based option risk classification engine
  (`OptionExposure`, `RiskClassification::{DefinedRisk, PartiallyDefined, UnboundedRisk}`,
  `classify_group()`, `portfolio_max_loss()`). Evaluates the piecewise-linear expiration payoff
  at every held strike instead of hand-written formulas per structure — correctly handles
  naked legs, verticals, iron condors/butterflies with one algorithm.
- ✅ Hedge detection (`src/risk/invariants.rs` `NoNakedLongPremium`) previously matched any
  short on the same underlying+expiry regardless of option type — a short put would
  incorrectly "hedge" a long call. Now buckets by `(root, expiry, option_type)` and requires
  same-type quantity coverage.
- ✅ `MaxLossWithinLimit` previously approximated risk as `strike × |qty| × 100` (silently wrong
  for naked short calls, which are unbounded). Now uses `payoff::portfolio_max_loss()` and
  flags unbounded risk unconditionally, not just as a %-of-equity threshold.
- ✅ Backtest/live parity: `backtesting::engine.rs` now routes every SHORT position through
  the SAME `risk::manage_open_positions()` the live bot uses, via a new
  `manage_short_positions_shared()` — removing the last duplicate exit-condition
  implementation. (Long positions and multi-leg spread/condor legs keep the existing
  time/%-based logic — `PositionMonitor` is architecturally short-premium-only, so applying it
  to longs would be incorrect, not a reasonable unification.)
- 🐛 **Found while wiring the above up:** `PositionMonitor::evaluate()` hardcoded
  `Utc::now()` for "today" — fine for live trading, but fatal once reused by the backtester:
  a 2024 simulated date vs. the real wall-clock date made every historical short position
  look instantly expired (0% win rate on every short-premium backtest). Fixed by threading an
  explicit `today: NaiveDate` through `PositionMonitor::evaluate()` and
  `manage_open_positions()` (8 call sites updated); live callers still pass
  `Utc::now().date_naive()`, the backtester passes simulated time. Also fixed
  `tests/helpers/mod.rs::generate_synthetic_stock_data()`, whose dates wrapped every 30 days
  instead of advancing — a latent bug exposed by the same fix.
- ⏭️ Skipped as cosmetic/no-risk: #7 (spread terminology in comments/logs) and #8 (README
  placeholder clone URL).
- **Any previously-saved `performance_matrix.json` / backtest results predate these fixes and
  should be regenerated** (`dollarbill backtest --save`) before being trusted again.
- 765 tests, zero failures (16 ignored) — up from 748/16 (added payoff.rs's 9 tests, 4 new
  invariants/position_monitor/engine regression tests pinning the fixes above).

**What still has gaps:**

| Gap | Impact | Effort |
|-----|--------|--------|
| Assignment-race window (risk-check-to-submit gap) only closed reactively, not preventively | Medium | Medium |
| Partial multi-leg fill has no HTTP-level mock test (only invariant-layer coverage) | Low | Medium |
| Iron condor Variant G: regime pinning at entry would fix 20.95% DD regression | Medium | Low |
| Live options approval required for Alpaca live (separate from paper) | HIGH | External |

---

## Phase 2: Close the Loop ✅ COMPLETE

All P2.x items are done.

### P2.1 — Position Close Logic ✅
`position_monitor.rs`: BSM-based P&L for SL/TP, 50%-credit target, 21-DTE rule,
call-side roll/ITM defense. Config: `credit_target_pct`, `max_position_days`.

### P2.2 — IV Rank in Live Bot ✅
IV rank computed from vol surface CSV. `min_iv_rank` config key gates short-vol signals.

### P2.3 — RegimeDetector + StrategyMatcher ✅
Both wired into the live bot order pipeline via `RegimePipeline`. `AuditLog` records
regime at signal time and fill time.

### P2.4 — performance_matrix.json ✅
Populated via `dollarbill backtest --save` across all 15 symbols (Aug 28, 2026); results written to
`BACKTEST_REPORT.md`. Re-run the same command to refresh after any strategy/config change.

**Config keys (all live):**
```json
"profit_target_pct": 0.50,
"stop_loss_pct": 2.00,
"max_position_days": 21,
"credit_target_pct": 0.50,
"block_long_premium": true,
"min_momentum_short_put": -0.05,
"sell_assigned_stock": true,
"max_positions_per_symbol": 2,
"spot_provider": "alpaca"
```

### P2.5 — advanced_classifier.rs stubs ✅
All 3 stubs implemented: `calculate_sr_strength()`, `calculate_sector_relative_vol()`,
`calculate_sector_relative_momentum()` with real algorithms.

---

## Phase 3: Data & Pricing Quality ✅ COMPLETE

### P3.1 — Live Options Chain Feed ✅
`src/market_data/options_feed.rs` + `LiveIvCache`. Refreshes every 15 min during session.
Yahoo Finance crumb-based auth fixed.

### P3.2 — Vol Surface Calibration Loop ✅
Background Heston recalibration every 30 min via `tokio::spawn`. Configurable via
`spot_provider` (`alpaca` / `yfinance` / `finnhub`). Params written to
`data/{symbol}_heston_params.json`.

### P3.3 — Greeks Hedging ✅
Portfolio delta/vega/gamma logged after each order. Hedge alerts emitted when delta
exceeds `max_portfolio_delta` threshold.

---

## Phase 4: Deployment & Observability ✅ COMPLETE

### P4.1 — Dashboard ✅
`src/bin/dashboard.rs` (ratatui): live P&L, Greeks, circuit breaker state, signals.

### P4.2 — Alerting ✅
Email via `lettre` in `src/alerting/mod.rs`. Triggers on circuit breaker, fills, errors,
daily loss > 3%.

### P4.3 — Docker / systemd ✅
`Dockerfile` + `deploy/dollarbill.service`. Ubuntu server compatible.
Cross-platform scripts in `scripts/`.

---

## Success Metrics (Updated September 2026)

- [x] Live bot opens **and closes** positions automatically
- [x] Zero positions held past `max_position_days` without close (21-DTE rule)
- [x] IV rank filter reduces false signals in flat-IV periods
- [x] `performance_matrix.json` populated from real backtest run
- [x] `StrategyMatcher` produces non-default recommendations (wired via RegimePipeline)
- [x] 765 tests passing (16 ignored)
- [x] Paper trading session: bot runs for a full market day without crash
- [x] Shared `manage_open_positions()` used identically by live bot and backtesting
- [x] Runtime invariant checker actively flattens risk on violation (not just circuit-breaker flag)

---

## What NOT to Build Next

- ❌ More example programs (already 30+)
- ❌ More documentation pages (existing docs are comprehensive)
- ❌ REST API / web UI (out of scope)
- ❌ Iron condor Variant G suppression of HighVol entries (raises DD; not worth it)

---

### P4.2 — Alerting ✅
Email via `lettre` in `src/alerting/mod.rs`. Triggers on circuit breaker, fills, errors,
daily loss > 3%.

### P4.3 — Docker / systemd ✅
`Dockerfile` + `deploy/dollarbill.service`. Ubuntu server compatible.
Cross-platform scripts in `scripts/`.

---

## Phase 5: ML Integration (Optional)

The `config/trading_bot_config.json` has ML sections that currently do nothing.
Real ML integration requires PyO3 to call into Python.

**Scope (if pursued):**
- `src/ml/` module with PyO3 bridge
- Train price direction model on 5-year closes (random forest or LSTM)
- Use model confidence as additional signal gate in live bot
- A/B test: strategy-only vs strategy+ML over paper trading period

**Honest assessment:** High effort. Defer until live trading approval is obtained and the
paper trading session demonstrates stability over multiple market weeks.

---

## Priority Ranking (September 2026)

| Priority | Item | Why |
|----------|------|-----|
| 🔴 1 | Entry-time regime pinning in iron condor | Fixes Variant G DD regression (20.95% → ~18%) |
| 🟠 2 | Live options approval (Alpaca) | Required before any live trading |
| ⚪ 3 | Phase 5 ML | Defer until live trading is stable |

- ❌ More example programs (27 is already too many)
- ❌ More documentation pages (14 docs pages is sufficient)
- ❌ PyO3 / ML integration (premature — live bot is incomplete)
- ❌ Spread strategy in live bot (phase 2 should consolidate, not expand)
- ❌ REST API / web UI (out of scope, no demand signal)

---

## Phase V: Validation & Backtesting Realism (1–2 days)

> Origin: Validation Plan audit, March 22, 2026.  
> Separates "pricing calculator" from "production-grade system."  
> All items below are buildable against existing data. Fabricated items
> (CMA-ES, SVI surface from OHLCV, historical Alpaca chains) are excluded.

---

### V0 — Data Integrity (do first; everything downstream depends on it)

**Files to create/change:** `py/validate_data.py`

The full 2025 TSLA dataset is in `data/tsla_one_year.csv` (251 rows, Jan 2–Jan 2, 2026).  
`data/tesla_one_year.csv` has a different header format (row 2 is ticker labels) — the script must handle both.

```python
# py/validate_data.py
import pandas as pd, numpy as np, sys

for path in ["data/tsla_one_year.csv", "data/tesla_one_year.csv"]:
    df = pd.read_csv(path, parse_dates=["Date"], index_col="Date",
                     comment="#", skip_blank_lines=True)
    # Drop ticker-label rows (non-numeric Date index)
    df = df[pd.to_numeric(df["Close"], errors="coerce").notna()]
    df["Close"] = df["Close"].astype(float)
    assert df.index.is_monotonic_increasing, f"{path}: dates not sorted"
    assert (df["Close"] > 0).all(), f"{path}: non-positive closes"
    ann_vol = df["Close"].pct_change().std() * np.sqrt(252)
    max_dd  = (df["Close"] / df["Close"].cummax() - 1).min()
    assert 0.50 < ann_vol < 1.50, f"{path}: ann vol {ann_vol:.1%} outside sane range"
    print(f"{path}: {len(df)} rows | ann_vol={ann_vol:.1%} | max_dd={max_dd:.1%}")
print("Phase 0 PASSED")
```

**Expected output:**
- Annualized realized vol ≈ 85–110% (TSLA 2025 reality)
- Max drawdown ≈ -40% to -50% (Feb–Mar 2025 crash from ~410 → ~222)

**Also add to `tests/verify_data.rs`:**
```rust
#[test]
fn tsla_csv_integrity() {
    let h = load_csv_closes("data/tsla_one_year.csv").unwrap();
    assert!(h.len() >= 240, "expected ~251 trading days");
    assert!(h.iter().all(|d| d.close > 0.0), "non-positive close");
}
```

---

### V1 — Pricing Engine Validation ✅ COMPLETE (April 11, 2026)

> Implemented in `tests/pricing_validation.rs` (commit `4f29352`, batch fix `HestonCfCache`).
> All 4 kill-criterion tests pass in release. `py/validate_pricing.py --rust` green.

**Files changed:** `tests/pricing_validation.rs` (created), `py/validate_pricing.py` (existing, verified)

#### V1a — 10k random BSM batch test ✅  
The existing `validate_pricing.py` tests ≈20 specific points. Add:

```python
# at bottom of validate_pricing.py  -- section: "Batch BSM tolerance"
import random
random.seed(42)
failures = 0
for _ in range(10_000):
    S = random.uniform(50, 500)
    K = S * random.uniform(0.7, 1.3)
    T = random.uniform(0.05, 2.0)
    r = random.uniform(0.01, 0.08)
    sig = random.uniform(0.10, 1.20)
    ql_price = ql_bsm_call(S, K, T, r, sig)   # existing helper
    rs_price = rust_bsm_call(S, K, T, r, sig)  # existing --rust subprocess
    if abs(ql_price - rs_price) > 0.001:
        failures += 1
assert failures == 0, f"BSM batch: {failures}/10000 options exceeded $0.001 threshold"
print(f"BSM batch 10k: PASSED (all within $0.001 of QuantLib)")
```

_Note: skip `--rust` integration if subprocess is slow; run in-process via `cffi` or just
against internal scipy reference. The threshold of `< 0.001 USD` is already met per
existing tests — this hardens it statistically._

#### V1b — Heston batch speed bench ✅

`tests/pricing_validation.rs` enforces this as a kill-criterion test (`heston_batch_50x10_under_1500us`).
Uses `HestonCfCache::new()` + `GaussLaguerreRule` 32-node: CF computed once per maturity,
50 strikes priced via phase multiplication — passes 1.5ms in release. Original approach
(500 individual `heston_call_carr_madan` calls) was 495ms — 330× too slow.

`benches/heston_pricing.rs` already exists. A `50_strikes × 10_expiries` criterion group can be added:

```rust
// benches/heston_pricing.rs  -- add this bench group
fn bench_heston_surface(c: &mut Criterion) {
    let params = HestonParams { s0: 250.0, v0: 0.04, kappa: 2.0, theta: 0.04,
                                sigma: 0.3, rho: -0.7, r: 0.05, t: 1.0 };
    let strikes: Vec<f64> = (0..50).map(|i| 150.0 + i as f64 * 4.0).collect();
    let expiries: Vec<f64> = (1..=10).map(|i| i as f64 * 0.1).collect();
    c.bench_function("heston_surface_500_prices", |b| {
        b.iter(|| {
            for &t in &expiries {
                for &k in &strikes {
                    let mut p = params.clone();
                    p.t = t;
                    heston_call_carr_madan(p.s0, k, t, p.r, &p);
                }
            }
        })
    });
}
```

**Pass threshold:** 500 prices < 1.5 ms on a single core  
(`cargo bench -- heston_surface_500` — expected ~0.3–0.8 ms based on existing timing)

#### V1c — Greeks relative error vs QuantLib ✅
Implemented as `bsm_delta_vs_finite_difference` in `tests/pricing_validation.rs`.
Also covered by `tests/unit/models/test_quantlib_reference.rs` and `test_greeks.rs`.
Add a single assertion to `test_quantlib_reference.rs` to guard the `< 0.5%` bar explicitly:

```rust
#[test]
fn greeks_relative_error_vs_quantlib() {
    // QuantLib AnalyticHestonEngine finite-difference references (precomputed)
    let ql_delta = 0.6323;
    let ql_vega  = 37.82;
    let params = /* classic params */;
    let result = black_scholes_call(100.0, 100.0, 1.0, 0.05, 0.2);
    assert!((result.delta - ql_delta).abs() / ql_delta < 0.005,
        "delta relative error > 0.5%");
    assert!((result.vega  - ql_vega ).abs() / ql_vega  < 0.005,
        "vega relative error > 0.5%");
}
```

**What NOT to build (yet):**
- ❌ CMA-ES calibrator — only Nelder-Mead exists; CMA-ES is new work; defer to Phase 3
- ❌ SVI surface fit from OHLCV — the CSV has no implied vols; not possible without options chain
- ❌ Historical Alpaca options snapshots — paper accounts don't have historical chains

---

### V2 — Backtesting Realism

**Files to change:** `src/backtesting/metrics.rs`, `src/backtesting/engine.rs`

#### V2a — Add missing metrics to `BacktestMetrics`

`metrics.rs` already has Sharpe, Sortino, max drawdown, win rate, profit factor.  
**Add:**

```rust
// src/backtesting/metrics.rs
pub calmar_ratio: f64,   // annual_return / max_drawdown_pct.abs()
pub expectancy: f64,     // avg_win * win_rate - avg_loss * (1 - win_rate)
```

Both are trivial to compute from data already in `BacktestMetrics`. Calmar requires
annualizing the total return (divide by `trading_days / 252`).

**Calmar threshold:** The plan demands Calmar > 3.0. This is **unrealistic for TSLA
short strangles in a year with a -46% drawdown regime.** Use Calmar > 1.0 as the
pass threshold for a single-stock vol-selling strategy. Calmar > 3.0 is only
achievable on cherry-picked periods.

#### V2b — In-sample / out-of-sample date-range split

Add to `BacktestEngine`:

```rust
// src/backtesting/engine.rs
pub fn run_date_range(
    &mut self,
    symbol: &str,
    history: Vec<HistoricalDay>,
    vol_threshold: f64,
    start: &str,   // "2025-01-01"
    end: &str,     // "2025-06-30"
) -> BacktestResult
```

Filter `history` to `[start, end]` by date string prefix match. No new dependencies.

**Usage in tests:**
```rust
// in-sample: Jan–Jun 2025
let is_result  = engine.run_date_range("TSLA", h.clone(), 0.35, "2025-01", "2025-06");
// out-of-sample: Jul–Dec 2025
let oos_result = engine.run_date_range("TSLA", h.clone(), 0.35, "2025-07", "2025-12");
assert!(oos_result.metrics.sharpe_ratio > -1.0, "OOS Sharpe below -1");
```

#### V2c — Named stress scenario replay

Add to `BacktestEngine`:

```rust
pub struct StressScenario {
    pub label: &'static str,
    pub start: &'static str,
    pub end:   &'static str,
    pub max_loss_threshold: f64,  // fraction of equity, e.g. 0.25
}

pub const TSLA_2025_SCENARIOS: &[StressScenario] = &[
    StressScenario { label: "Feb-Mar crash",  start: "2025-02-25", end: "2025-03-10", max_loss_threshold: 0.25 },
    StressScenario { label: "Apr 9 IV crush", start: "2025-04-07", end: "2025-04-11", max_loss_threshold: 0.15 },
];

pub fn run_stress(&mut self, symbol: &str, history: Vec<HistoricalDay>,
                  vol_threshold: f64, scenario: &StressScenario) -> BacktestResult
```

**Add smoke test:**
```rust
#[test]
fn stress_feb_mar_crash_survivable() {
    let h = load_csv_closes("data/tsla_one_year.csv").unwrap();
    let result = engine.run_stress("TSLA", h, 0.35,
        &TSLA_2025_SCENARIOS[0]);
    // A 25% max loss in a -46% underlying crash is realistic for a
    // hedged strategy; increase to 0.40 for naked short strangles
    assert!(result.metrics.max_drawdown_pct < 25.0,
        "Feb-Mar crash max drawdown {:.1}% exceeded 25%",
        result.metrics.max_drawdown_pct);
}
```

---

### V3 — Regime & Tail Risk Validation

**Files to change:** `src/analysis/regime_detector.rs`, `src/backtesting/engine.rs`,  
`src/portfolio/risk_analytics.rs`  
**Files to create:** `tests/unit/models/test_monte_carlo_cvar.rs`

#### V3a — Regime-tagged backtest output

`RegimeDetector::detect(closes)` already exists and produces `MarketRegime` per bar.  
Wire it into backtest reporting:

```rust
// src/backtesting/engine.rs
pub struct RegimeMetrics {
    pub regime: MarketRegime,
    pub sharpe: f64,
    pub max_dd: f64,
    pub trade_count: usize,
}

// BacktestResult gains:
pub regime_breakdown: Vec<RegimeMetrics>,
```

Tag each bar's P&L with the regime at that bar. Aggregate Sharpe and drawdown
per regime bucket.

**What NOT to build:** HMM regime detection. The existing 21-day rolling vol
clustering in `RegimeDetector` is equivalent and already passes its own 17 tests.
HMM adds weeks of work for no practical improvement on monthly timeframes.

#### V3b — Monte Carlo CVaR test

`HestonMonteCarlo` already supports 100k paths and 500 steps.  
`portfolio/risk_analytics.rs` already has `calculate_cvar()`.

**New test file** `tests/unit/models/test_monte_carlo_cvar.rs`:

```rust
#[test]
fn heston_monte_carlo_cvar_within_bounds() {
    // TSLA-like params: high vol-of-vol regime
    let params = HestonParams {
        s0: 250.0, v0: 0.09, kappa: 1.5, theta: 0.09,
        sigma: 1.0, rho: -0.9, r: 0.05, t: 1.0 / 252.0,
    };
    let config = MonteCarloConfig { n_paths: 10_000, n_steps: 1, seed: 42,
                                    use_antithetic: true };
    let mc = HestonMonteCarlo::new(params.clone(), config).unwrap();
    let daily_returns = mc.simulate_daily_returns();  // new helper — see below
    let var_99  = percentile(&daily_returns, 0.01);   // 1st percentile = worst 1%
    let cvar_99 = daily_returns.iter()
        .filter(|&&r| r < var_99)
        .sum::<f64>() / daily_returns.iter().filter(|&&r| r < var_99).count() as f64;

    assert!(cvar_99.abs() < 0.08,
        "1-day 99% CVaR {:.2}% exceeds 8% equity limit", cvar_99 * 100.0);
}

#[test]
fn heston_1yr_cvar_99_below_18pct() {
    // 1-year horizon, 10k paths: 99th percentile tail loss < 18%
    let params = HestonParams { s0: 100.0, v0: 0.04, kappa: 2.0, theta: 0.04,
                                sigma: 0.3, rho: -0.7, r: 0.05, t: 1.0 };
    let config = MonteCarloConfig { n_paths: 10_000, n_steps: 252, seed: 42,
                                    use_antithetic: true };
    let mc  = HestonMonteCarlo::new(params, config).unwrap();
    let annual_pnl = mc.simulate_annual_pnl_pct();  // new helper
    let cvar = compute_cvar_99(&annual_pnl);
    assert!(cvar < 0.18, "1-year 99% CVaR {:.1}% > 18%", cvar * 100.0);
}
```

**New helpers needed in `src/models/heston.rs`:**
- `simulate_daily_returns(&self) -> Vec<f64>` — run 1-step MC, return `(S_1 - S_0) / S_0` per path
- `simulate_annual_pnl_pct(&self) -> Vec<f64>` — run 252-step MC, return terminal `(S_T - S_0) / S_0` per path

Both are 10-line additions using the existing `simulate_path` infrastructure.

**Threshold adjustments from the original plan:**
- 1-day worst-case `< 8%` ✅ keep as-is (reasonable for non-leveraged position)
- 1-year 99% CVaR `< 18%` ✅ keep as-is (applies to a single ATM option, not equity)
- Regime max DD `< 12%` ❌ change to `< 35%` — 12% is impossible for short strangles
  on TSLA in a 120% realized-vol regime (Feb–Mar 2025 saw underlying lose 46%)

---

## Validation Phase Priority Table

| ID | Item | Effort | Blocks | Do First? |
|----|------|--------|--------|-----------|
| V0 | `py/validate_data.py` data integrity script | 30 min | nothing | **Yes** |
| V0 | `tests/verify_data.rs` CSV Rust smoke test | 15 min | nothing | **Yes** |
| V1a | 10k random BSM batch in `validate_pricing.py` | 1 hr | nothing | Yes |
| V1b | Heston surface 500-price bench in `benches/` | 1 hr | nothing | Yes |
| V1c | Greeks `< 0.5%` explicit assertion | 30 min | nothing | Yes |
| V2a | `calmar_ratio` + `expectancy` in `metrics.rs` | 1 hr | V2b,V2c | Yes |
| V2b | `run_date_range()` in `engine.rs` | 2 hr | V2c | Yes |
| V2c | Named stress scenarios + Feb-Mar/ Apr-9 test | 2 hr | V2b | Yes |
| V3a | Regime-tagged `BacktestResult` breakdown | 3 hr | V3b | Yes |
| V3b | MC `simulate_daily_returns` + CVaR test | 2 hr | — | Yes |
| — | CMA-ES calibrator | 2 days | SVI surface | **Defer** |
| — | SVI surface from OHLCV | 2 days | options data | **Skip** — no IV in CSV |
| — | Historical Alpaca IV chains | N/A | — | **Skip** — not available |
| — | HMM regime detection | 3 days | — | **Skip** — existing clustering sufficient |

**Total for "Yes" items: ~13 hours across 2 days**

---

## Phase V4: Live Paper + Statistical Rigor

> Origin: Phase 4 audit, March 22, 2026.  
> Three of five originally-proposed items are valid and buildable.  
> Two items (OOS Sharpe > 2.0, max DD < 15%) had unrealistic thresholds —  
> corrected below based on actual TSLA 2025 data (-46% underlying crash).

---

### V4.1 — Bootstrap Sharpe Confidence Interval  
**Effort:** ~2 hours. No new crates required.

Add to `src/backtesting/metrics.rs`:

```rust
/// Bootstraps the Sharpe ratio CI at `confidence` level (e.g. 0.95).
/// Uses n_bootstrap resamples. Returns (lower, upper) percentile bounds.
pub fn bootstrap_sharpe_ci(
    returns: &[f64],
    n_bootstrap: usize,
    confidence: f64,
    seed: u64,
) -> (f64, f64) {
    let n = returns.len();
    let mut bootstrap_sharpes: Vec<f64> = Vec::with_capacity(n_bootstrap);
    let mut rng = SplitMix64::new(seed);
    for _ in 0..n_bootstrap {
        let sample: Vec<f64> = (0..n)
            .map(|_| returns[rng.next_u64() as usize % n])
            .collect();
        bootstrap_sharpes.push(compute_sharpe(&sample));
    }
    bootstrap_sharpes.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let alpha = 1.0 - confidence;
    let lo = bootstrap_sharpes[(alpha / 2.0 * n_bootstrap as f64) as usize];
    let hi = bootstrap_sharpes[((1.0 - alpha / 2.0) * n_bootstrap as f64) as usize];
    (lo, hi)
}
```

**Usage in tests:** CI straddling zero is a *warning* (insufficient data), not a
hard failure. For a 30-day paper period the CI will be wide by design.

**Test to add:**
```rust
#[test]
fn bootstrap_ci_positive_returns_above_zero() {
    let returns: Vec<f64> = vec![0.002; 250]; // flat +0.2% per day
    let (lo, _hi) = bootstrap_sharpe_ci(&returns, 1000, 0.95, 42);
    assert!(lo > 0.0, "CI lower bound should be positive for strongly positive returns");
}
```

---

### V4.2 — Walk-Forward Optimization  
**Effort:** 1–2 days. Requires V2b `run_date_range()` first.

The originally proposed "auto-kill if params drift >10%" is **wrong as written**.
Parameter magnitudes naturally shift with market regime — a 10% drift in a
`min_confidence` param from 0.60 → 0.54 is expected and healthy.

**Correct gate:** Walk-forward *out-of-sample Sharpe < 0.0* for two consecutive
30-day windows → pause live bot and emit alert. This tests whether the model
is still predictive, not whether params changed arbitrarily.

Add to `src/backtesting/`:

```rust
pub struct WalkForwardConfig {
    pub in_sample_days: usize,   // e.g. 180
    pub oos_days: usize,         // e.g. 30
    pub param_grid: Vec<BotParams>,
    pub kill_threshold_sharpe: f64,  // e.g. 0.0
}

pub struct WalkForwardResult {
    pub windows: Vec<WalkForwardWindow>,
    pub mean_oos_sharpe: f64,
    pub degraded_windows: usize,
}

pub fn walk_forward_test(
    engine: &mut BacktestEngine,
    symbol: &str,
    history: Vec<HistoricalDay>,
    config: WalkForwardConfig,
) -> WalkForwardResult
```

**Integration with live bot:** On each 30-day boundary, re-run walk-forward
on the preceding 6-month window. If `mean_oos_sharpe < kill_threshold_sharpe`,
log a critical alert and optionally halt new position-opening.

---

### V4.3 — Diebold-Mariano vs Benchmark   ⚠️ Deprioritised

**Why deprioritised:** DM tests forecast accuracy, not risk-adjusted returns.
It's well-suited for prediction models; less meaningful for a short-vol strategy
with no directional forecast. The correct benchmark test is the bootstrap
Sharpe CI above (does the CI exclude zero?).

**If you want it anyway:** Implement in Python against the 30-day equity curve.
```python
# py/dm_test.py
from scipy.stats import norm
import numpy as np

def dm_test(e1, e2, h=1):
    """Diebold-Mariano test. e1=strategy errors, e2=benchmark errors."""
    d = e1**2 - e2**2
    n = len(d)
    dm_stat = np.mean(d) / (np.std(d, ddof=1) / np.sqrt(n))
    p_value = 2 * norm.cdf(-abs(dm_stat))
    return dm_stat, p_value
```
Use daily `equity_curve_pct_change - benchmark_pct_change` as the loss series.

**No Rust implementation needed.** Do not add `statrs` crate for this.

---

### V4.4 — Prometheus Metrics (optional, operational quality)  
**Effort:** 1 day. Requires adding a new crate.

Add to `Cargo.toml`:
```toml
prometheus-client = "0.22"
```

Expose a `/metrics` HTTP endpoint in `src/metrics/mod.rs` with:
- `dollarbill_trades_total{symbol, side}` — counter
- `dollarbill_position_pnl_pct{symbol}` — gauge
- `dollarbill_circuit_breaker_trips_total` — counter
- `dollarbill_daily_loss_pct` — gauge

**Honest assessment:** This is a quality-of-life feature for production
monitoring. It is **not an acceptance gate** for the bot's validity.
SQLite already provides a full audit log via `TradeRecord` and `PositionRecord`.
Add Prometheus *after* Phase 2 (close logic) and Phase V validation are done.

---

### V4 Corrected Final Acceptance Thresholds

The originally proposed thresholds have been corrected against TSLA 2025 reality:

| Criterion | Proposed | **Corrected** | Rationale |
|-----------|----------|---------------|-----------|
| OOS Sharpe (2025-H2) | > 2.0 | **> 0.5** | Sharpe 2.0 is top-decile hedge-fund; TSLA vol-selling in crash year. Sharpe 1.0 is excellent. |
| Max drawdown (paper 30d) | < 15% | **< 30%** | TSLA had -46% underlying in Feb-Mar; 15% is impossible without multi-leg hedging |
| Live profit factor (30d) | > 1.8 | **> 1.5** | Realistic for short-vol in cooperative regime; 1.8 is achievable but weather-dependent |
| Bootstrap Sharpe CI | — | **CI lower > -0.5** | Not overlapping deeply negative is the gate; zero-crossing in 30d is expected |
| Walk-forward OOS Sharpe | — | **> 0.0 each window** | Two consecutive negative windows → pause bot |
| Audit trail | SQLite | **SQLite sufficient** | `TradeRecord`/`PositionRecord` already cover this; Prometheus is optional |
| All Phase V validations | — | **must pass** | V0–V3b thresholds as specified in Phase V above |

---

## Updated Success Metrics (all phases)

- [ ] `py/validate_data.py` passes with TSLA ann_vol in [50%, 150%]
- [ ] BSM batch: 0/10000 options exceed $0.001 vs QuantLib
- [ ] Heston surface bench: 500 prices in < 1.5 ms
- [ ] Greeks relative error: Δ and ν both < 0.5% vs QuantLib reference
- [ ] `calmar_ratio` computed and > 1.0 on in-sample 2025-H1
- [ ] Out-of-sample backtest (2025-H2) Sharpe > -1.0 (hard pass), > 0.5 (target)
- [ ] Feb-Mar 2025 stress: max drawdown < 35% (realistic, not fantasy)
- [ ] Apr-9 2025 stress: max drawdown < 15% (IV crush is recoverable)
- [ ] Per-regime metrics visible in backtest output
- [ ] 1-day 99% CVaR < 8% of equity (Heston TSLA-like params)
- [ ] 1-year 99% CVaR < 18% (Heston standard params)
- [ ] Bootstrap Sharpe CI lower bound > -0.5 after 30-day paper run
- [ ] Walk-forward OOS Sharpe > 0.0 for at least 2 of 3 windows
- [ ] Live profit factor > 1.5 over first 500 trades
- [ ] No uncharted crash: max daily loss < 5% for any single session
- [ ] Total tests: 660+ after all new validation tests

---

## April 2026 Audit — Priority Fix List

> Source: external code review, April 10, 2026.
> Six claimed flaws were checked against the actual codebase.
> Two were wrong, two were partially wrong, two were correct.

### Confirmed Problems (implement in order)

| Priority | Item | Status | Details |
|----------|------|--------|---------|
| 🔴 1 | **Replace Nelder-Mead with CMA-ES for Heston calibration** | ❌ Not done | `calibrate_heston()` in `src/calibration/heston_calibrator.rs` uses 500-iteration Nelder-Mead. On noisy real chains (TSLA vol regime switching), simplex stagnates at local minima. CMA-ES or differential evolution required. Zero-dependency pure Rust CMA-ES is ~300 lines. |
| 🔴 2 | **Add SVI per-expiry smile fit with butterfly arbitrage check** | ❌ Not done | Current smile fitting: cubic spline (can produce negative butterfly density) or SABR (breaks at extreme strikes). No no-arb enforcement at the surface level. Edge signals derived from an arbitrageable surface are unreliable. SVI parameterization: σ²(k) = a + b(ρ(k−m) + √((k−m)² + σ²)); butterfly check: d²C/dK² ≥ 0. |
| 🟠 3 | **Halve position size in HighVol regime** | ❌ Not done | `RegimeDetector` classifies correctly and gates which strategies fire, but `suggested_size` in `PositionDecision` is NOT reduced when `regime == HighVol`. When realized vol > 40% (TSLA Feb-Mar 2025 reality), the bot was still sizing at normal contract counts. Fix: in `live_bot.rs`, after `pm.can_take_position()`, multiply `qty` by 0.5 (round up) when `regime == MarketRegime::HighVol`. |
| 🟡 4 | **Add vanna, volga, charm to Greeks struct and portfolio aggregation** | ❌ Not done | `Greeks` struct has Δ, Γ, θ, vega, ρ. `HigherOrderGreeks` has speed, zomma, color. Missing: **vanna** = ∂Δ/∂σ = ∂²V/∂S∂σ, **volga** = ∂²V/∂σ² (vega convexity), **charm** = ∂Δ/∂t (delta decay). These matter for multi-leg hedging. All three are closed-form in BSM. Add to `bs_mod.rs` and aggregate in `risk_analytics.rs`. |
| 🟡 5 | **Calibrate slippage params against actual TSLA Feb-Mar 2025 spread behavior** | ⚠️ Structure OK, params not validated | `PanicWidening` and `FullMarketImpact` models exist in `engine.rs`. But `normal_vol`, `panic_exponent`, `cap_multiplier` values are chosen by convention, not fitted to real spread data. Run the stress scenario with `SlippageModel::PanicWidening { normal_vol: 0.25, panic_exponent: 2.0 }` on the TSLA Feb-Mar window and verify the slippage-adjusted P&L is materially worse than the flat model. |

### Claimed Problems That Were Wrong

| Claim | Verdict | Reality |
|-------|---------|---------|
| "Options trading is paper-only simulation" | ❌ False | Live bot submits real Alpaca API options orders. QCOM position is live proof. |
| "No regime detection" | ❌ False | `RegimeDetector` in `src/analysis/regime_detector.rs` classifies 5 regimes per bar; live bot gates strategy weights. Gap is position sizing, not detection. |

### Claimed Problems That Were Partially Wrong

| Claim | Verdict | Reality |
|-------|---------|---------|
| "No portfolio-level Greeks (vanna, volga, charm)" | ⚠️ Partial | First-order Greeks (Δ,Γ,θ,vega) ARE aggregated. Higher-order (speed, zomma, color) exist. Vanna/volga/charm genuinely missing. |
| "Backtester is optimistic (no real bid-ask, weak slippage)" | ⚠️ Partial | Five slippage models including `PanicWidening` exist. Problem is params not calibrated to actual spread observations, not missing architecture. |
