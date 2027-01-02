//! Dynamic house-wide annual electricity budget with proration protection & spike tolerance.
//!
//! Computes nominal and dynamically rebalanced daily/monthly allowances across the active
//! billing year (`billing_start_date`, `MM-DD`), strictly prorating historical savings or
//! deficits over actually observed SQLite days to avoid phantom credit on young databases.

use chrono::{Datelike, NaiveDate, TimeZone};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

use crate::core::domain_constants::analytics::{
    efficiency_defaults::SECONDS_PER_DAY,
    energy_defaults::{
        BUDGET_STATUS_DISABLED, BUDGET_STATUS_EXCEEDED, BUDGET_STATUS_OK,
        BUDGET_STATUS_SPIKE_TOLERATED, BUDGET_STATUS_WARNING, DEFAULT_ANNUAL_BUDGET_KWH,
        DEFAULT_BILLING_START_DATE, DEFAULT_BUDGET_TOLERANCE_PCT, MONTH_DAYS, WH_PER_KWH,
    },
};
use crate::core::energy_analytics::{
    EnergySample, integrate_counter_window, slice_bounded_samples,
};
use crate::core::error::{AppError, AppResult};
use crate::core::psychrometrics::round_decimals;
use crate::core::time_util::resolve_home_tz;

// =============================================================================
/// Persisted house annual electricity budget parameters (`system_settings`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnergyBudgetConfig {
    /// Target annual electricity budget (`kWh/year`; `0.0` = disabled).
    pub annual_budget_kwh: f64,
    /// Annual billing-period start date (`"MM-DD"`, default `"01-01"`).
    pub billing_start_date: String,
    /// Configurable trend & spike tolerance percentage (`1.0..=200.0 %`, default `20.0`).
    pub budget_tolerance_percent: f64,
}

impl Default for EnergyBudgetConfig {
    /// Returns default disabled house annual budget settings (`0.0 kWh`, `"01-01"`, `20.0 %`).
    fn default() -> Self {
        Self {
            annual_budget_kwh: DEFAULT_ANNUAL_BUDGET_KWH,
            billing_start_date: DEFAULT_BILLING_START_DATE.to_owned(),
            budget_tolerance_percent: DEFAULT_BUDGET_TOLERANCE_PCT,
        }
    }
}

// =============================================================================
/// Computed house annual electricity budget status attached to `EnergySummary.budget`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnergyBudgetSummary {
    /// Configured annual electricity budget (`kWh/year`; `0.0` = disabled).
    pub annual_budget_kwh: f64,
    /// Configured billing-period start date (`"MM-DD"`).
    pub billing_start_date: String,
    /// Configured trend & spike tolerance percentage (`%`).
    pub budget_tolerance_percent: f64,
    /// Inclusive start date (`"YYYY-MM-DD"`) of the active billing year.
    pub billing_period_start: String,
    /// Exclusive end date (`"YYYY-MM-DD"`) of the active billing year.
    pub billing_period_end: String,
    /// Total calendar days in the active billing year (`365` or `366`).
    pub period_total_days: u32,
    /// Elapsed calendar days in the active billing year up to now.
    pub elapsed_period_days: f64,
    /// Observed SQLite metering days inside the active billing year (proration guard).
    pub observed_period_days: f64,
    /// Remaining calendar days in the active billing year (`>= 1.0`).
    pub remaining_period_days: f64,
    /// Total metered energy consumed in the active billing year so far (`kWh`).
    pub period_consumed_kwh: f64,
    /// Static nominal daily average derived from `annual_budget_kwh / period_total_days`.
    pub nominal_daily_budget_kwh: f64,
    /// Static nominal 30-day average (`nominal_daily_budget_kwh * 30.0`).
    pub nominal_monthly_budget_kwh: f64,
    /// Cumulative observed savings (`> 0`) or deficit (`< 0`) in `kWh`.
    pub budget_balance_kwh: f64,
    /// Remaining budget for the rest of the active billing year (`>= 0.0 kWh`, `0.0` once exhausted).
    pub remaining_budget_kwh: f64,
    /// Dynamically rebalanced daily allowance smoothed across `max(remaining_period_days, 30.0)`.
    pub dynamic_daily_allowance_kwh: f64,
    /// Dynamically rebalanced 30-day allowance (`dynamic_daily_allowance_kwh * 30.0`).
    pub dynamic_monthly_allowance_kwh: f64,
    /// Classification (`"disabled"`, `"ok"`, `"spike_tolerated"`, `"warning"`, `"exceeded"`).
    pub budget_status: String,
}

// =============================================================================
/// Resolved active billing-year boundaries in local home time.
struct BillingWindow {
    /// Start UNIX epoch (`s`) at local `00:00:00`.
    start_ts: f64,
    /// Formatted inclusive start date (`"YYYY-MM-DD"`).
    start_iso: String,
    /// Formatted exclusive end date (`"YYYY-MM-DD"`).
    end_iso: String,
    /// Calendar day count (`365` or `366`).
    total_days: u32,
}

// =============================================================================
/// Validates and normalizes a `"MM-DD"` billing start date string.
///
/// # Errors
/// Returns [`AppError::Validation`] if `raw` does not match a valid calendar `"MM-DD"`.
pub fn validate_billing_start_date(raw: &str) -> AppResult<String> {
    let trimmed = raw.trim();
    let Some((m_str, d_str)) = trimmed.split_once('-') else {
        return Err(AppError::Validation(
            "billing_start_date must be formatted as MM-DD (e.g. 01-01)".into(),
        ));
    };
    let month = m_str
        .parse::<u32>()
        .map_err(|_| AppError::Validation("billing_start_date month must be 01..=12".into()))?;
    let day = d_str
        .parse::<u32>()
        .map_err(|_| AppError::Validation("billing_start_date day must be 01..=31".into()))?;
    let max_day = max_days_in_month(month)
        .ok_or_else(|| AppError::Validation("billing_start_date month must be 01..=12".into()))?;
    if day < 1 || day > max_day {
        return Err(AppError::Validation(format!(
            "billing_start_date day must be between 01 and {max_day:02} for month {month:02}"
        )));
    }
    Ok(format!("{month:02}-{day:02}"))
}

// =============================================================================
/// Computes the dynamic house [`EnergyBudgetSummary`] from per-meter `EnergySample` series.
#[must_use]
pub fn compute_house_budget_summary(
    cfg: &EnergyBudgetConfig,
    meter_samples: &[Vec<EnergySample>],
    today_kwh: f64,
    rate_7d_kwh: f64,
    now_ts: f64,
    tz_name: Option<&str>,
) -> EnergyBudgetSummary {
    let win = resolve_billing_window(&cfg.billing_start_date, now_ts, resolve_home_tz(tz_name));
    let (period_kwh, max_obs_secs) =
        integrate_period_consumption(meter_samples, win.start_ts, now_ts);
    let total_f = f64::from(win.total_days);
    let elapsed = ((now_ts - win.start_ts) / SECONDS_PER_DAY).clamp(0.0, total_f);
    let observed = (max_obs_secs / SECONDS_PER_DAY).clamp(0.0, elapsed);
    let actual_remaining = (total_f - elapsed).max(0.0);
    let remaining_denom = actual_remaining.max(1.0);
    let m = compute_prorated_budget_metrics(
        cfg.annual_budget_kwh,
        total_f,
        observed,
        actual_remaining,
        period_kwh,
    );
    let annual = cfg.annual_budget_kwh.max(0.0);
    let tol = cfg.budget_tolerance_percent;
    let status = classify_budget_status(annual, tol, today_kwh, rate_7d_kwh, m.4, m.2, m.0);
    assemble_budget_summary(cfg, &win, (elapsed, observed, remaining_denom), m, status)
}

// =============================================================================
/// Computes `(period_kwh, nominal_daily, balance, remaining_budget, dynamic_daily)`.
fn compute_prorated_budget_metrics(
    annual_budget_kwh: f64,
    total_days: f64,
    observed_days: f64,
    actual_remaining_days: f64,
    period_kwh: f64,
) -> (f64, f64, f64, f64, f64) {
    let annual = annual_budget_kwh.max(0.0);
    let nominal_daily = annual / total_days;
    if annual <= 0.0 {
        return (period_kwh, 0.0, 0.0, 0.0, 0.0);
    }
    let balance = observed_days * nominal_daily - period_kwh;
    if period_kwh >= annual {
        return (period_kwh, nominal_daily, balance, 0.0, 0.0);
    }
    let rebalance_days = actual_remaining_days.max(MONTH_DAYS);
    let dynamic_daily = (nominal_daily + balance / rebalance_days).max(0.0);
    let remaining_budget =
        (actual_remaining_days * dynamic_daily).min((annual - period_kwh).max(0.0));
    (
        period_kwh,
        nominal_daily,
        balance,
        remaining_budget,
        dynamic_daily,
    )
}

// =============================================================================
/// Sums `[start_ts, now_ts]` meter consumption (`kWh`) and tracks max observed seconds.
fn integrate_period_consumption(
    meter_samples: &[Vec<EnergySample>],
    start_ts: f64,
    now_ts: f64,
) -> (f64, f64) {
    let mut total_wh = 0.0_f64;
    let mut max_obs_secs = 0.0_f64;
    for series in meter_samples {
        let sliced = slice_bounded_samples(series, start_ts, now_ts);
        let (wh, obs) = integrate_counter_window(&sliced, now_ts);
        total_wh += wh;
        if obs > max_obs_secs {
            max_obs_secs = obs;
        }
    }
    (total_wh / WH_PER_KWH, max_obs_secs)
}

// =============================================================================
/// Classifies the current house energy trajectory with washer-dryer spike tolerance.
fn classify_budget_status(
    annual_budget_kwh: f64,
    tolerance_pct: f64,
    today_kwh: f64,
    rate_7d: f64,
    dynamic_daily: f64,
    balance_kwh: f64,
    period_consumed_kwh: f64,
) -> &'static str {
    if annual_budget_kwh <= 0.0 {
        return BUDGET_STATUS_DISABLED;
    }
    let tol = (tolerance_pct / 100.0).max(0.01);
    let trend_limit = dynamic_daily * (1.0 + tol);
    let spike_limit = dynamic_daily * (1.0 + 2.0 * tol);
    let annual_exhausted = period_consumed_kwh >= annual_budget_kwh || dynamic_daily <= 0.0;
    if annual_exhausted || rate_7d > trend_limit || (today_kwh > spike_limit && balance_kwh <= 0.0)
    {
        return BUDGET_STATUS_EXCEEDED;
    }
    if today_kwh > dynamic_daily
        && rate_7d <= trend_limit
        && (today_kwh <= spike_limit || balance_kwh > 0.0)
    {
        return BUDGET_STATUS_SPIKE_TOLERATED;
    }
    if today_kwh > dynamic_daily || rate_7d > dynamic_daily {
        return BUDGET_STATUS_WARNING;
    }
    BUDGET_STATUS_OK
}

// =============================================================================
/// Rounds computed values into the serializable [`EnergyBudgetSummary`] contract.
fn assemble_budget_summary(
    cfg: &EnergyBudgetConfig,
    win: &BillingWindow,
    (elapsed_days, observed_days, remaining_days): (f64, f64, f64),
    (period_kwh, nominal_daily, balance, remaining_budget, dynamic_daily): (
        f64,
        f64,
        f64,
        f64,
        f64,
    ),
    status: &str,
) -> EnergyBudgetSummary {
    EnergyBudgetSummary {
        annual_budget_kwh: round_decimals(cfg.annual_budget_kwh.max(0.0), 1),
        billing_start_date: cfg.billing_start_date.clone(),
        budget_tolerance_percent: round_decimals(cfg.budget_tolerance_percent, 1),
        billing_period_start: win.start_iso.clone(),
        billing_period_end: win.end_iso.clone(),
        period_total_days: win.total_days,
        elapsed_period_days: round_decimals(elapsed_days, 1),
        observed_period_days: round_decimals(observed_days, 1),
        remaining_period_days: round_decimals(remaining_days, 1),
        period_consumed_kwh: round_decimals(period_kwh, 3),
        nominal_daily_budget_kwh: round_decimals(nominal_daily, 3),
        nominal_monthly_budget_kwh: round_decimals(nominal_daily * MONTH_DAYS, 2),
        budget_balance_kwh: round_decimals(balance, 3),
        remaining_budget_kwh: round_decimals(remaining_budget, 3),
        dynamic_daily_allowance_kwh: round_decimals(dynamic_daily, 3),
        dynamic_monthly_allowance_kwh: round_decimals(dynamic_daily * MONTH_DAYS, 2),
        budget_status: status.to_owned(),
    }
}

// =============================================================================
/// Resolves the active local billing-year `[start, end)` window containing `now_ts`.
fn resolve_billing_window(billing_start_mmdd: &str, now_ts: f64, tz: Tz) -> BillingWindow {
    let (month, day) = parse_mmdd_or_default(billing_start_mmdd);
    let now_local = tz
        .timestamp_opt(now_ts.floor() as i64, 0)
        .single()
        .map(|dt| dt.date_naive());
    let Some(today) = now_local else {
        return fallback_billing_window(now_ts);
    };
    let this_year_start = clamped_naive_date(today.year(), month, day);
    let (start_date, end_date) = if today >= this_year_start {
        (
            this_year_start,
            clamped_naive_date(today.year() + 1, month, day),
        )
    } else {
        (
            clamped_naive_date(today.year() - 1, month, day),
            this_year_start,
        )
    };
    let start_ts = local_midnight_epoch(tz, start_date, now_ts);
    let total_days = u32::try_from((end_date - start_date).num_days()).unwrap_or(365);
    BillingWindow {
        start_ts,
        start_iso: start_date.format("%Y-%m-%d").to_string(),
        end_iso: end_date.format("%Y-%m-%d").to_string(),
        total_days: total_days.max(365),
    }
}

// =============================================================================
/// Converts a local [`NaiveDate`] midnight into a UNIX epoch timestamp (`f64` seconds),
/// stepping across midnight spring-forward DST gaps (`01:00` / `02:00`) when required.
fn local_midnight_epoch(tz: Tz, date: NaiveDate, fallback: f64) -> f64 {
    for hour in [0_u32, 1, 2] {
        if let Some(naive_dt) = date.and_hms_opt(hour, 0, 0)
            && let Some(dt) = tz.from_local_datetime(&naive_dt).earliest()
        {
            return dt.timestamp() as f64;
        }
    }
    fallback
}

// =============================================================================
/// Builds a valid [`NaiveDate`], clamping `02-29` to `02-28` in non-leap years.
fn clamped_naive_date(year: i32, month: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(year, month, day)
        .or_else(|| NaiveDate::from_ymd_opt(year, month, day.saturating_sub(1).max(1)))
        .or_else(|| NaiveDate::from_ymd_opt(year, 1, 1))
        .unwrap_or(NaiveDate::MIN)
}

// =============================================================================
/// Parses `"MM-DD"` into `(month, day)`, falling back to `(1, 1)` on malformed input.
fn parse_mmdd_or_default(mmdd: &str) -> (u32, u32) {
    let Ok(norm) = validate_billing_start_date(mmdd) else {
        return (1, 1);
    };
    let Some((m, d)) = norm.split_once('-') else {
        return (1, 1);
    };
    (m.parse::<u32>().unwrap_or(1), d.parse::<u32>().unwrap_or(1))
}

// =============================================================================
/// Returns maximum valid day count for calendar `month` (`1..=12`, Feb = `29`).
const fn max_days_in_month(month: u32) -> Option<u32> {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 => Some(29),
        _ => None,
    }
}

// =============================================================================
/// Builds a deterministic 365-day fallback window if `now_ts` cannot be mapped to local date.
fn fallback_billing_window(now_ts: f64) -> BillingWindow {
    BillingWindow {
        start_ts: now_ts,
        start_iso: "1970-01-01".to_owned(),
        end_iso: "1971-01-01".to_owned(),
        total_days: 365,
    }
}
