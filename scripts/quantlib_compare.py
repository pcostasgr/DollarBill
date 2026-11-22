"""Compare DollarBill pricing against QuantLib for accuracy and speed.

Run from the repo root:
    cargo build --release --example quantlib_bench
    python scripts/quantlib_compare.py
"""
import json, random, subprocess, time, sys
import numpy as np
import QuantLib as ql

random.seed(42)
N_EU, N_AM, N_HE, STEPS = 3000, 300, 400, 100
TODAY = ql.Date(2, 1, 2026)
ql.Settings.instance().evaluationDate = TODAY
DC, CAL = ql.Actual365Fixed(), ql.NullCalendar()

def days(): return random.randint(2, 730)

def gen():
    eu, am, he = [], [], []
    for _ in range(N_EU):
        d = days(); eu.append(dict(s=100.0, k=round(100 * random.uniform(0.7, 1.3), 2), d=d, t=d / 365.0,
            r=random.uniform(0, 0.06), v=random.uniform(0.08, 0.9), q=random.choice([0.0, random.uniform(0, 0.04)])))
    for _ in range(N_AM):
        d = days(); am.append(dict(s=100.0, k=round(100 * random.uniform(0.7, 1.3), 2), d=d, t=d / 365.0,
            r=random.uniform(0.005, 0.06), v=random.uniform(0.1, 0.8), q=random.choice([0.0, random.uniform(0, 0.04)])))
    for _ in range(N_HE):
        d = random.randint(14, 730); he.append(dict(s=100.0, k=round(100 * random.uniform(0.7, 1.3), 2), d=d, t=d / 365.0,
            r=random.uniform(0, 0.05), v0=random.uniform(0.01, 0.25), theta=random.uniform(0.02, 0.25),
            kappa=random.uniform(0.3, 5.0), xi=random.uniform(0.1, 1.0), rho=random.uniform(-0.9, 0.0)))
    return dict(bsm=eu, american=am, heston=he, steps=STEPS)

def curves(r, q):
    return (ql.YieldTermStructureHandle(ql.FlatForward(TODAY, r, DC)),
            ql.YieldTermStructureHandle(ql.FlatForward(TODAY, q, DC)))

def ql_bsm(c):
    rf, dv = curves(c['r'], c['q'])
    vol = ql.BlackVolTermStructureHandle(ql.BlackConstantVol(TODAY, CAL, c['v'], DC))
    proc = ql.BlackScholesMertonProcess(ql.QuoteHandle(ql.SimpleQuote(c['s'])), dv, rf, vol)
    out = []
    for typ in (ql.Option.Call, ql.Option.Put):
        o = ql.VanillaOption(ql.PlainVanillaPayoff(typ, c['k']), ql.EuropeanExercise(TODAY + c['d']))
        o.setPricingEngine(ql.AnalyticEuropeanEngine(proc))
        out += [o.NPV(), o.delta(), o.gamma(), o.theta(), o.vega(), o.rho()]
    return out

def ql_am(c, engine):
    rf, dv = curves(c['r'], c['q'])
    vol = ql.BlackVolTermStructureHandle(ql.BlackConstantVol(TODAY, CAL, c['v'], DC))
    proc = ql.BlackScholesMertonProcess(ql.QuoteHandle(ql.SimpleQuote(c['s'])), dv, rf, vol)
    out = []
    for typ in (ql.Option.Call, ql.Option.Put):
        o = ql.VanillaOption(ql.PlainVanillaPayoff(typ, c['k']), ql.AmericanExercise(TODAY, TODAY + c['d']))
        if engine == 'crr': o.setPricingEngine(ql.BinomialVanillaEngine(proc, 'crr', STEPS))
        elif engine == 'crr5000': o.setPricingEngine(ql.BinomialVanillaEngine(proc, 'crr', 5000))
        elif engine == 'fd': o.setPricingEngine(ql.FdBlackScholesVanillaEngine(proc, 1000, 1000))
        out.append(o.NPV())
    return out

def ql_he(c, tight=False):
    rf, dv = curves(c['r'], 0.0)
    proc = ql.HestonProcess(rf, dv, ql.QuoteHandle(ql.SimpleQuote(c['s'])), c['v0'], c['kappa'], c['theta'], c['xi'], c['rho'])
    eng = ql.AnalyticHestonEngine(ql.HestonModel(proc), 1e-12, 100000) if tight else ql.AnalyticHestonEngine(ql.HestonModel(proc))
    o = ql.VanillaOption(ql.PlainVanillaPayoff(ql.Option.Call, c['k']), ql.EuropeanExercise(TODAY + c['d']))
    o.setPricingEngine(eng)
    return o.NPV()

def timed(fn, items, reps):
    best = 1e9
    for _ in range(reps):
        t = time.perf_counter(); res = [fn(i) for i in items]; best = min(best, time.perf_counter() - t)
    return res, best

def stats(a, b, rel_floor=1e-3):
    a, b = np.array(a, float), np.array(b, float)
    abs_e = np.abs(a - b)
    rel = abs_e / np.maximum(np.abs(b), rel_floor)
    return dict(n=a.size, max_abs=float(abs_e.max()), mean_abs=float(abs_e.mean()),
                max_rel=float(rel.max()), p99_rel=float(np.percentile(rel, 99)), nan=int(np.isnan(a).sum()))

def fmt(name, s):
    print(f"  {name:<14} n={s['n']:<6} max_abs={s['max_abs']:.3e} mean_abs={s['mean_abs']:.3e} "
          f"max_rel={s['max_rel']:.3e} p99_rel={s['p99_rel']:.3e} nan={s['nan']}")

cases = gen()
json.dump(cases, open('quantlib_cases.json', 'w'))
subprocess.check_call(['target/release/examples/quantlib_bench.exe', 'quantlib_cases.json', 'quantlib_rust.json'])
rust = json.load(open('quantlib_rust.json'))

print("=== European BSM (price + greeks, call & put, with dividend yield) ===")
q_bsm, t_q_bsm = timed(ql_bsm, cases['bsm'], 3)
R, Q = np.array(rust['bsm']), np.array(q_bsm)
names = ['price', 'delta', 'gamma', 'theta', 'vega', 'rho']
for off, side in ((0, 'call'), (6, 'put')):
    for i, n in enumerate(names):
        fmt(f"{side} {n}", stats(R[:, off + i], Q[:, off + i]))
n_opt = len(cases['bsm']) * 2
print(f"  speed: Rust {rust['t_bsm']*1e3:.3f} ms vs QuantLib {t_q_bsm*1e3:.1f} ms for {n_opt} priced options w/ greeks "
      f"=> {t_q_bsm/rust['t_bsm']:.0f}x ; Rust {rust['t_bsm']/n_opt*1e9:.0f} ns/option, QL {t_q_bsm/n_opt*1e6:.1f} us/option")
th = np.abs(R[:, 3] - Q[:, 3]); print(f"  theta diff sample (first 3 mismatches > 1e-6): {[(round(R[i,3],6), round(Q[i,3],6)) for i in np.where(th>1e-6)[0][:3]]}")

print("\n=== American options (binomial, %d steps) ===" % STEPS)
R = np.array(rust['american'])
q_crr, t_crr = timed(lambda c: ql_am(c, 'crr'), cases['american'], 2)
q_fd, t_fd = timed(lambda c: ql_am(c, 'fd'), cases['american'], 1)
q_big, _ = timed(lambda c: ql_am(c, 'crr5000'), cases['american'][:60], 1)
q_crr, q_fd, q_big = np.array(q_crr), np.array(q_fd), np.array(q_big)
for i, side in enumerate(('call', 'put')):
    fmt(f"{side} vs QL CRR", stats(R[:, i], q_crr[:, i]))
    fmt(f"{side} vs QL FD", stats(R[:, i], q_fd[:, i]))
    fmt(f"QLCRR vs FD", stats(q_crr[:, i], q_fd[:, i]))
    fmt(f"{side} vs CRR5000", stats(R[:60, i], q_big[:, i]))
n_opt = len(cases['american']) * 2
print(f"  speed: Rust {rust['t_american']*1e3:.1f} ms vs QL CRR {t_crr*1e3:.1f} ms ({t_crr/rust['t_american']:.1f}x) "
      f"vs QL FD(1000x1000) {t_fd*1e3:.0f} ms for {n_opt} options")

print("\n=== Heston European call ===")
R = np.array(rust['heston'])
q_h, t_h = timed(ql_he, cases['heston'], 3)
q_ht, t_ht = timed(lambda c: ql_he(c, True), cases['heston'], 1)
fmt("vs QL default", stats(R, q_h)); fmt("vs QL tight", stats(R, q_ht)); fmt("QLdef vs tight", stats(q_h, q_ht))
err = np.abs(R - np.array(q_ht)); worst = np.argsort(-err)[:5]
for i in worst:
    c = cases['heston'][i]; print(f"   worst: err={err[i]:.4e} rust={R[i]:.5f} ql={q_ht[i]:.5f} K={c['k']} T={c['t']:.3f} v0={c['v0']:.3f} th={c['theta']:.3f} k={c['kappa']:.2f} xi={c['xi']:.2f} rho={c['rho']:.2f}")
print(f"  speed: Rust {rust['t_heston']*1e3:.2f} ms vs QL {t_h*1e3:.1f} ms for {len(R)} calls => {t_h/rust['t_heston']:.1f}x ; "
      f"Rust {rust['t_heston']/len(R)*1e6:.1f} us/call, QL {t_h/len(R)*1e6:.1f} us/call")
print("  (note: each Rust call rebuilds its CF cache for a single strike; QL builds a model per case too)")
