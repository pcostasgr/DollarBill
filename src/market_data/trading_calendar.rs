//! Exchange trading days, so expiry exits count sessions rather than calendar days.
//!
//! Loaded from Alpaca's `/v2/calendar` (holidays included). Outside the loaded
//! range, or when nothing was loaded, every weekday counts as a trading day.
use chrono::{Datelike, NaiveDate, Weekday};
use std::collections::BTreeSet;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TradingCalendar {
    days: BTreeSet<NaiveDate>,
    /// Inclusive range the `days` set is authoritative for.
    range: Option<(NaiveDate, NaiveDate)>,
}

impl TradingCalendar {
    /// Weekdays only: no holiday data.
    pub fn weekdays() -> Self { Self::default() }

    /// Exact trading days for `start..=end`; weekdays are assumed outside it.
    pub fn from_days(days: impl IntoIterator<Item = NaiveDate>, start: NaiveDate, end: NaiveDate) -> Self {
        let days: BTreeSet<_> = days.into_iter().filter(|d| (start..=end).contains(d)).collect();
        Self { days, range: (start <= end).then_some((start, end)) }
    }

    /// Last date with exact data, if any.
    pub fn known_through(&self) -> Option<NaiveDate> { self.range.map(|r| r.1) }

    pub fn is_trading_day(&self, date: NaiveDate) -> bool {
        match self.range {
            Some((start, end)) if (start..=end).contains(&date) => self.days.contains(&date),
            _ => !matches!(date.weekday(), Weekday::Sat | Weekday::Sun),
        }
    }

    /// The trading day strictly before `date`.
    pub fn previous_trading_day(&self, date: NaiveDate) -> NaiveDate {
        let mut day = date;
        // Markets never close for more than a couple of weeks; the bound only
        // guards against a malformed calendar.
        for _ in 0..30 {
            day = day.pred_opt().unwrap_or(day);
            if self.is_trading_day(day) { return day; }
        }
        day
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate { NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap() }

    #[test]
    fn weekdays_skip_the_weekend() {
        let cal = TradingCalendar::weekdays();
        // Monday 2027-01-04 expiry → close on Friday 2027-01-01 (no holiday data).
        assert_eq!(cal.previous_trading_day(d("2027-01-04")), d("2027-01-01"));
        assert_eq!(cal.previous_trading_day(d("2026-12-31")), d("2026-12-30"));
        assert!(!cal.is_trading_day(d("2026-12-27")));
    }

    #[test]
    fn loaded_days_skip_holidays_and_weekdays_hold_outside_the_range() {
        // Dec 2026: Christmas falls on Friday the 25th, the 26th is a Saturday.
        // Weekdays alone would pick the holiday for a Monday 12-28 expiry.
        assert_eq!(TradingCalendar::weekdays().previous_trading_day(d("2026-12-28")), d("2026-12-25"));
        let open = ["2026-12-21", "2026-12-22", "2026-12-23", "2026-12-24", "2026-12-28"];
        let cal = TradingCalendar::from_days(open.map(d), d("2026-12-21"), d("2026-12-28"));
        assert!(!cal.is_trading_day(d("2026-12-25")));
        assert_eq!(cal.previous_trading_day(d("2026-12-28")), d("2026-12-24"));
        assert_eq!(cal.known_through(), Some(d("2026-12-28")));
        // Past the loaded range, weekdays again.
        assert!(cal.is_trading_day(d("2026-12-29")));
        assert_eq!(cal.previous_trading_day(d("2026-12-30")), d("2026-12-29"));
    }
}
