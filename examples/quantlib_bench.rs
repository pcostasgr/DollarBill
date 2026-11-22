// Prices cases from a JSON file and writes results + timings for comparison with QuantLib.
// Usage: quantlib_bench <cases.json> <out.json>
use dollarbill::models::american::{american_call_binomial, american_put_binomial, BinomialConfig};
use dollarbill::models::bs_mod::{black_scholes_merton_call, black_scholes_merton_put};
use dollarbill::models::heston::HestonParams;
use dollarbill::models::heston_analytical::heston_call;
use serde_json::{json, Value};
use std::time::Instant;

fn best_of<F: FnMut()>(reps: usize, mut f: F) -> f64 {
    let mut best = f64::MAX;
    for _ in 0..reps {
        let t = Instant::now();
        f();
        best = best.min(t.elapsed().as_secs_f64());
    }
    best
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cases: Value = serde_json::from_str(&std::fs::read_to_string(&args[1]).unwrap()).unwrap();
    let f = |c: &Value, k: &str| c[k].as_f64().unwrap();

    let eu = cases["bsm"].as_array().unwrap();
    let am = cases["american"].as_array().unwrap();
    let he = cases["heston"].as_array().unwrap();
    let steps = cases["steps"].as_u64().unwrap() as usize;

    let bsm_all = || -> Vec<[f64; 12]> {
        eu.iter().map(|c| {
            let (s, k, t, r, v, q) = (f(c, "s"), f(c, "k"), f(c, "t"), f(c, "r"), f(c, "v"), f(c, "q"));
            let a = black_scholes_merton_call(s, k, t, r, v, q);
            let b = black_scholes_merton_put(s, k, t, r, v, q);
            [a.price, a.delta, a.gamma, a.theta, a.vega, a.rho, b.price, b.delta, b.gamma, b.theta, b.vega, b.rho]
        }).collect()
    };
    let bsm_res = bsm_all();
    let bsm_t = best_of(20, || { std::hint::black_box(bsm_all()); });

    let cfg = |q: f64| BinomialConfig { n_steps: steps, use_dividends: q > 0.0, dividend_yield: q };
    let am_all = || -> Vec<[f64; 2]> {
        am.iter().map(|c| {
            let (s, k, t, r, v, q) = (f(c, "s"), f(c, "k"), f(c, "t"), f(c, "r"), f(c, "v"), f(c, "q"));
            [american_call_binomial(s, k, t, r, v, &cfg(q)), american_put_binomial(s, k, t, r, v, &cfg(q))]
        }).collect()
    };
    let am_res = am_all();
    let am_t = best_of(3, || { std::hint::black_box(am_all()); });

    let he_all = || -> Vec<f64> {
        he.iter().map(|c| {
            let p = HestonParams { s0: f(c, "s"), v0: f(c, "v0"), kappa: f(c, "kappa"), theta: f(c, "theta"),
                sigma: f(c, "xi"), rho: f(c, "rho"), r: f(c, "r"), t: f(c, "t") };
            heston_call(p.s0, f(c, "k"), p.t, p.r, &p)
        }).collect()
    };
    let he_res = he_all();
    let he_t = best_of(5, || { std::hint::black_box(he_all()); });

    let out = json!({
        "bsm": bsm_res, "american": am_res, "heston": he_res,
        "t_bsm": bsm_t, "t_american": am_t, "t_heston": he_t,
    });
    std::fs::write(&args[2], out.to_string()).unwrap();
}
