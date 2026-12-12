// Performance metrics and analytics

use crate::backtesting::position::Position;
use crate::backtesting::trade::Trade;

#[derive(Debug, Clone)]
pub struct EquityCurve {
    pub dates: Vec<String>,
    pub equity: Vec<f64>,
    pub drawdown: Vec<f64>,
}

impl Default for EquityCurve {
    fn default() -> Self {
        Self::new()
    }
}

impl EquityCurve {
    pub fn new() -> Self {
        Self {
            dates: Vec::new(),
            equity: Vec::new(),
            drawdown: Vec::new(),
        }
    }
    
    pub fn add_point(&mut self, date: String, equity: f64) {
        self.dates.push(date);
        self.equity.push(equity);
        
        // Calculate drawdown from peak
        let peak = self.equity.iter().fold(f64::NEG_INFINITY, |a, &b| a.max(b));
        let drawdown = if peak > 0.0 {
            ((equity - peak) / peak) * 100.0
        } else {
            0.0
        };
        self.drawdown.push(drawdown);
    }
}

#[derive(Debug)]
pub struct PerformanceMetrics {
    pub total_trades: usize,
    pub winning_trades: usize,
    pub losing_trades: usize,
    pub win_rate: f64,
    
    pub total_pnl: f64,
    pub total_return_pct: f64,
    pub avg_win: f64,
    pub avg_loss: f64,
    pub largest_win: f64,
    pub largest_loss: f64,
    pub profit_factor: f64,
    
    pub sharpe_ratio: f64,
    pub sortino_ratio: f64,
    pub max_drawdown: f64,
    pub max_drawdown_pct: f64,
    
    pub avg_days_held: f64,
    pub total_commissions: f64,
    pub total_slippage: f64,
}

impl PerformanceMetrics {
    pub fn calculate(
        positions: &[Position],
        trades: &[Trade],
        initial_capital: f64,
        equity_curve: &EquityCurve,
        risk_free_rate: f64,
    ) -> Self {
        let closed_positions: Vec<_> = positions.iter()
            .filter(|p| matches!(p.status, crate::backtesting::position::PositionStatus::Closed | crate::backtesting::position::PositionStatus::Expired))
            .collect();
        
        let total_trades = closed_positions.len();
        let winning_trades = closed_positions.iter().filter(|p| p.is_winner()).count();
        let losing_trades = total_trades - winning_trades;
        let win_rate = if total_trades > 0 {
            (winning_trades as f64 / total_trades as f64) * 100.0
        } else {
            0.0
        };
        
        // P&L calculations
        let total_pnl: f64 = closed_positions.iter().map(|p| p.realized_pnl).sum();
        let total_return_pct = if initial_capital > 0.0 {
            (total_pnl / initial_capital) * 100.0
        } else {
            0.0
        };
        
        let wins: Vec<f64> = closed_positions.iter()
            .filter(|p| p.is_winner())
            .map(|p| p.realized_pnl)
            .collect();
        let losses: Vec<f64> = closed_positions.iter()
            .filter(|p| !p.is_winner())
            .map(|p| p.realized_pnl.abs())
            .collect();
        
        let avg_win = if !wins.is_empty() {
            wins.iter().sum::<f64>() / wins.len() as f64
        } else {
            0.0
        };
        
        let avg_loss = if !losses.is_empty() {
            losses.iter().sum::<f64>() / losses.len() as f64
        } else {
            0.0
        };
        
        let largest_win = wins.iter().fold(0.0_f64, |a, &b| a.max(b));
        let largest_loss = losses.iter().fold(0.0_f64, |a, &b| a.max(b));
        
        let total_wins: f64 = wins.iter().sum();
        let total_losses: f64 = losses.iter().sum();
        let profit_factor = if total_losses > 0.0 {
            total_wins / total_losses
        } else if total_wins > 0.0 {
            f64::INFINITY
        } else {
            0.0
        };
        
        // Sharpe and Sortino ratios
        let daily_rf = risk_free_rate / 252.0;
        let sharpe_ratio = Self::calculate_sharpe_ratio(&equity_curve.equity, daily_rf);
        let sortino_ratio = Self::calculate_sortino_ratio(&equity_curve.equity, daily_rf);
        
        // Max drawdown
        let (max_drawdown, max_drawdown_pct) = Self::calculate_max_drawdown(&equity_curve.equity);
        
        // Average holding period
        let avg_days_held = if !closed_positions.is_empty() {
            closed_positions.iter().map(|p| p.days_held as f64).sum::<f64>() / closed_positions.len() as f64
        } else {
            0.0
        };
        
        // Total commissions and slippage
        let total_commissions: f64 = trades.iter().map(|t| t.commission).sum();
        let total_slippage: f64 = trades.iter().map(|t| t.slippage).sum();
        
        Self {
            total_trades,
            winning_trades,
            losing_trades,
            win_rate,
            total_pnl,
            total_return_pct,
            avg_win,
            avg_loss,
            largest_win,
            largest_loss,
            profit_factor,
            sharpe_ratio,
            sortino_ratio,
            max_drawdown,
            max_drawdown_pct,
            avg_days_held,
            total_commissions,
            total_slippage,
        }
    }
    
    /// Annualised Sharpe ratio: (mean_daily_excess_return / daily_std_dev) × √252.
    fn calculate_sharpe_ratio(equity_curve: &[f64], daily_rf: f64) -> f64 {
        if equity_curve.len() < 2 {
            return 0.0;
        }

        let returns: Vec<f64> = equity_curve.windows(2)
            .map(|w| (w[1] - w[0]) / w[0])
            .collect();

        let n = returns.len() as f64;
        let mean_excess = returns.iter().map(|r| r - daily_rf).sum::<f64>() / n;
        let variance = returns.iter()
            .map(|r| (r - (mean_excess + daily_rf)).powi(2))
            .sum::<f64>() / n;
        let std_dev = variance.sqrt();

        if std_dev > 1e-10 {
            mean_excess / std_dev * (252.0_f64).sqrt()
        } else {
            0.0
        }
    }

    /// Annualised Sortino ratio: (mean_daily_excess_return / daily_downside_dev) × √252.
    /// Downside deviation uses only returns that fall below the daily risk-free rate.
    fn calculate_sortino_ratio(equity_curve: &[f64], daily_rf: f64) -> f64 {
        if equity_curve.len() < 2 {
            return 0.0;
        }

        let returns: Vec<f64> = equity_curve.windows(2)
            .map(|w| (w[1] - w[0]) / w[0])
            .collect();

        let n = returns.len() as f64;
        let mean_excess = returns.iter().map(|r| r - daily_rf).sum::<f64>() / n;

        // Sum of squared shortfalls below the daily target (MAR = daily_rf)
        let downside_variance = returns.iter()
            .map(|r| { let shortfall = r - daily_rf; if shortfall < 0.0 { shortfall.powi(2) } else { 0.0 } })
            .sum::<f64>() / n;
        let downside_dev = downside_variance.sqrt();

        if downside_dev > 0.0 {
            mean_excess / downside_dev * (252.0_f64).sqrt()
        } else {
            0.0
        }
    }
    
    fn calculate_max_drawdown(equity_curve: &[f64]) -> (f64, f64) {
        if equity_curve.is_empty() {
            return (0.0, 0.0);
        }
        
        let mut peak = equity_curve[0];
        let mut max_dd = 0.0_f64;
        let mut max_dd_pct = 0.0_f64;
        
        for &equity in equity_curve {
            if equity > peak {
                peak = equity;
            }
            let dd = peak - equity;
            let dd_pct = if peak > 0.0 {
                (dd / peak) * 100.0
            } else {
                0.0
            };
            
            if dd > max_dd {
                max_dd = dd;
                max_dd_pct = dd_pct;
            }
        }
        
        (max_dd, max_dd_pct)
    }
}

#[derive(Debug)]
pub struct BacktestResult {
    pub symbol: String,
    pub start_date: String,
    pub end_date: String,
    pub initial_capital: f64,
    pub final_capital: f64,
    /// True when results come from paper/simulated trading, false for live.
    pub is_paper: bool,
    pub positions: Vec<Position>,
    pub trades: Vec<Trade>,
    pub equity_curve: EquityCurve,
    pub metrics: PerformanceMetrics,
}

impl BacktestResult {
    pub fn print_summary(&self) {
        println!("\n{}", "=".repeat(80));
        println!("BACKTEST RESULTS - {}", self.symbol);
        println!("{}", "=".repeat(80));
        println!("Period: {} to {}", self.start_date, self.end_date);
        println!("Initial Capital: ${:.2}", self.initial_capital);
        println!("Final Capital: ${:.2}", self.final_capital);
        println!();
        
        println!("📊 PERFORMANCE METRICS");
        println!("{}", "-".repeat(80));
        println!("Total P&L:        ${:>12.2}  ({:>6.2}%)",
                 self.metrics.total_pnl, self.metrics.total_return_pct);
        println!("Sharpe Ratio:     {:>12.2}", self.metrics.sharpe_ratio);
        println!("Sortino Ratio:    {:>12.2}", self.metrics.sortino_ratio);
        println!("Max Drawdown:     ${:>12.2}  ({:>6.2}%)",
                 self.metrics.max_drawdown, self.metrics.max_drawdown_pct);
        println!();
        
        println!("📈 TRADE STATISTICS");
        println!("{}", "-".repeat(80));
        println!("Total Trades:     {:>12}", self.metrics.total_trades);
        println!("Winning Trades:   {:>12}  ({:>6.2}%)", 
                 self.metrics.winning_trades, self.metrics.win_rate);
        println!("Losing Trades:    {:>12}", self.metrics.losing_trades);
        println!();
        println!("Average Win:      ${:>12.2}", self.metrics.avg_win);
        println!("Average Loss:     ${:>12.2}", self.metrics.avg_loss);
        println!("Largest Win:      ${:>12.2}", self.metrics.largest_win);
        println!("Largest Loss:     ${:>12.2}", self.metrics.largest_loss);
        println!("Profit Factor:    {:>12.2}", self.metrics.profit_factor);
        println!();
        println!("Avg Days Held:    {:>12.1}", self.metrics.avg_days_held);
        println!("Total Commissions:${:>12.2}", self.metrics.total_commissions);
        println!("Total Slippage:   ${:>12.2}", self.metrics.total_slippage);
        println!("{}", "=".repeat(80));
    }
    
    pub fn print_trades(&self, limit: usize) {
        println!("\n📋 TRADE HISTORY (Top {} by P&L)", limit);
        println!("{}", "-".repeat(120));
        println!("{:<6} {:<8} {:<5} {:<8} {:<10} {:<10} {:<10} {:<12} {:<8} {:<8}",
                 "ID", "Symbol", "Type", "Strike", "Entry", "Exit", "Days", "P&L", "ROI %", "Result");
        println!("{}", "-".repeat(120));
        
        let mut sorted_positions = self.positions.clone();
        sorted_positions.sort_by(|a, b| b.realized_pnl.partial_cmp(&a.realized_pnl).unwrap());
        
        for pos in sorted_positions.iter().take(limit) {
            if !matches!(pos.status, crate::backtesting::position::PositionStatus::Closed | 
                                     crate::backtesting::position::PositionStatus::Expired) {
                continue;
            }
            
            let option_type = match pos.option_type {
                crate::backtesting::position::OptionType::Call => "CALL",
                crate::backtesting::position::OptionType::Put => "PUT",
            };
            
            let result = if pos.is_winner() { "WIN ✓" } else { "LOSS ✗" };
            
            println!("{:<6} {:<8} {:<5} ${:<7.2} ${:<9.2} ${:<9.2} {:<10} ${:<11.2} {:>7.1}%  {}",
                     pos.id,
                     pos.symbol,
                     option_type,
                     pos.strike,
                     pos.entry_price,
                     pos.exit_price.unwrap_or(0.0),
                     pos.days_held,
                     pos.realized_pnl,
                     pos.roi(),
                     result);
        }
    }

    /// Serialize the result to a pretty-printed JSON string.
    /// Suitable for writing to a report file.
    pub fn to_json(&self) -> String {
        use serde_json::json;
        let trades: Vec<_> = self.positions.iter()
            .filter(|p| matches!(p.status,
                crate::backtesting::position::PositionStatus::Closed |
                crate::backtesting::position::PositionStatus::Expired))
            .map(|p| {
                let option_type = match p.option_type {
                    crate::backtesting::position::OptionType::Call => "call",
                    crate::backtesting::position::OptionType::Put  => "put",
                };
                json!({
                    "id":          p.id,
                    "symbol":      p.symbol,
                    "option_type": option_type,
                    "strike":      p.strike,
                    "entry_date":  p.entry_date,
                    "exit_date":   p.exit_date,
                    "entry_price": p.entry_price,
                    "exit_price":  p.exit_price,
                    "days_held":   p.days_held,
                    "realized_pnl":p.realized_pnl,
                    "roi_pct":     p.roi(),
                    "result":      if p.is_winner() { "win" } else { "loss" },
                })
            })
            .collect();

        let v = json!({
            "symbol":          self.symbol,
            "start_date":      self.start_date,
            "end_date":        self.end_date,
            "is_paper":        self.is_paper,
            "initial_capital": self.initial_capital,
            "final_capital":   self.final_capital,
            "metrics": {
                "total_trades":      self.metrics.total_trades,
                "winning_trades":    self.metrics.winning_trades,
                "losing_trades":     self.metrics.losing_trades,
                "win_rate":          self.metrics.win_rate,
                "total_pnl":         self.metrics.total_pnl,
                "total_return_pct":  self.metrics.total_return_pct,
                "avg_win":           self.metrics.avg_win,
                "avg_loss":          self.metrics.avg_loss,
                "largest_win":       self.metrics.largest_win,
                "largest_loss":      self.metrics.largest_loss,
                "profit_factor":     self.metrics.profit_factor,
                "sharpe_ratio":      self.metrics.sharpe_ratio,
                "sortino_ratio":     self.metrics.sortino_ratio,
                "max_drawdown":      self.metrics.max_drawdown,
                "max_drawdown_pct":  self.metrics.max_drawdown_pct,
                "avg_days_held":     self.metrics.avg_days_held,
                "total_commissions": self.metrics.total_commissions,
                "total_slippage":    self.metrics.total_slippage,
            },
            "trades": trades,
        });
        serde_json::to_string_pretty(&v).unwrap_or_default()
    }

    /// Serialize closed positions to CSV.
    /// Header: id,symbol,option_type,strike,entry_date,exit_date,entry_price,exit_price,days_held,realized_pnl,roi_pct,result
    pub fn to_csv(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::from(
            "id,symbol,option_type,strike,entry_date,exit_date,\
             entry_price,exit_price,days_held,realized_pnl,roi_pct,result\n",
        );
        let mut closed: Vec<&Position> = self.positions.iter()
            .filter(|p| matches!(p.status,
                crate::backtesting::position::PositionStatus::Closed |
                crate::backtesting::position::PositionStatus::Expired))
            .collect();
        closed.sort_by_key(|p| p.id);
        for p in closed {
            let opt = match p.option_type {
                crate::backtesting::position::OptionType::Call => "call",
                crate::backtesting::position::OptionType::Put  => "put",
            };
            let _ = writeln!(
                out,
                "{},{},{},{:.2},{},{},{:.4},{:.4},{},{:.2},{:.2},{}",
                p.id,
                p.symbol,
                opt,
                p.strike,
                p.entry_date,
                p.exit_date.as_deref().unwrap_or(""),
                p.entry_price,
                p.exit_price.unwrap_or(0.0),
                p.days_held,
                p.realized_pnl,
                p.roi(),
                if p.is_winner() { "win" } else { "loss" },
            );
        }
        out
    }
}
