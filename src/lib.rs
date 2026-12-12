// Library exports for dollarbill

// Numeric code: pricing/backtest entry points take many scalar inputs, and
// index loops mirror the published lattice/matrix algorithms.
#![allow(clippy::too_many_arguments, clippy::needless_range_loop)]
// `x.max(lo).min(hi)` maps NaN to a bound, while `f64::clamp` would propagate
// NaN into prices, sizes and scores. Keep the explicit form deliberately.
#![allow(clippy::manual_clamp)]

pub mod error;
pub mod models;
pub mod market_data;
pub mod strategies;
pub mod utils;
pub mod calibration;
pub mod backtesting;
pub mod alpaca;
pub mod config;
pub mod analysis;
pub mod portfolio;
pub mod streaming;
pub mod persistence;
pub mod alerting;
pub mod risk;
pub mod order_path;
pub mod build_info;
pub mod domain;
pub mod execution;
