//! Outdoor climate models (`Open-Meteo` current conditions, hourly slots, and 5-day forecast).
//!
//! Provides strongly typed snapshots for `GET /api/v1/weather` (`WeatherData`),
//! `GET /api/v1/state` (`CurrentWeather`), and `WEATHER_01` history serialization.

use chrono::Utc;
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::core::domain_constants::automation::weather_defaults::{
    HOURLY_FORECAST_SLOTS, HOURLY_STEP_HOURS, TIMEZONE, UNKNOWN_WEATHER_CODE,
    WEATHER_MAX_STALE_SECS, wmo_description,
};
use crate::core::heating_forecast::ForecastDayInput;
use crate::core::psychrometrics::{calculate_absolute_humidity, calculate_dew_point};

// =============================================================================
/// Live outdoor climate observation enriched with `WMO-No. 8` psychrometrics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CurrentWeather {
    /// Outdoor dry-bulb air temperature (`°C`).
    pub temperature: Option<f64>,
    /// Outdoor apparent (feels-like) temperature (`°C`).
    pub apparent_temperature: Option<f64>,
    /// Outdoor relative humidity (`%`).
    pub humidity: Option<f64>,
    /// Calculated outdoor dew point (`°C`).
    pub dew_point_c: Option<f64>,
    /// Calculated outdoor absolute humidity (`g/m³`).
    pub abs_humidity_gm3: Option<f64>,
    /// 10-meter wind speed (`km/h`).
    pub wind_speed: Option<f64>,
    /// `WMO Code 4677` condition code (`0`..=`99`, or `-1` when unknown).
    pub weather_code: i32,
    /// Human-readable WMO condition description (`"Clear sky"`, etc.).
    pub weather_description: String,
    /// Daylight indicator (`1` = day, `0` = night).
    pub is_day: u8,
}

impl CurrentWeather {
    /// Computes and populates `dew_point_c` and `abs_humidity_gm3` when temp & RH are valid.
    pub fn enrich_psychrometrics(&mut self) {
        if let (Some(temp), Some(rh)) = (self.temperature, self.humidity)
            && rh > 0.0
        {
            self.dew_point_c = Some(calculate_dew_point(temp, rh));
            self.abs_humidity_gm3 = Some(calculate_absolute_humidity(temp, rh));
            return;
        }
        self.dew_point_c = None;
        self.abs_humidity_gm3 = None;
    }

    /// Extracts `(temperature_c, abs_humidity_gm3)` for indoor `ventilation_advice` calculation.
    #[must_use]
    pub fn outdoor_psychrometrics(&self) -> (Option<f64>, Option<f64>) {
        (self.temperature, self.abs_humidity_gm3)
    }
}

// =============================================================================
/// Two-hour preview slot exposed in `GET /api/v1/weather` (`hourly` array).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HourlyForecastSlot {
    /// Local wall-clock time string (`"HH:MM"`).
    pub time: String,
    /// Forecast air temperature (`°C`).
    pub temperature: Option<f64>,
    /// `WMO Code 4677` condition code.
    pub weather_code: i32,
    /// Human-readable WMO condition description.
    pub weather_description: String,
}

// =============================================================================
/// Daily forecast summary exposed in `GET /api/v1/weather` (`daily` array).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DailyForecastSlot {
    /// ISO date (`"YYYY-MM-DD"`).
    pub date: String,
    /// `WMO Code 4677` condition code.
    pub weather_code: i32,
    /// Human-readable WMO condition description.
    pub weather_description: String,
    /// Forecast maximum temperature (`°C`).
    pub temp_max: Option<f64>,
    /// Forecast minimum temperature (`°C`).
    pub temp_min: Option<f64>,
    /// Sunrise timestamp (`"YYYY-MM-DDTHH:MM"`).
    pub sunrise: Option<String>,
    /// Sunset timestamp (`"YYYY-MM-DDTHH:MM"`).
    pub sunset: Option<String>,
}

// =============================================================================
/// Complete cached Open-Meteo weather snapshot matching `WeatherData` in `openapi.yaml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WeatherSnapshot {
    /// Adapter status (`"online"`, `"loading"`, `"offline"`, `"error"`, `"unknown"`).
    pub status: String,
    /// Resolved home IANA timezone (`"Europe/Berlin"`).
    pub timezone: String,
    /// Unix epoch timestamp (`s`) of the last successful Open-Meteo sync.
    pub last_update: Option<f64>,
    /// Current outdoor weather observation.
    pub current: Option<CurrentWeather>,
    /// Upcoming 2-hour forecast slots (`5` entries).
    pub hourly: Vec<HourlyForecastSlot>,
    /// Upcoming 5-day forecast entries.
    pub daily: Vec<DailyForecastSlot>,
}

impl Default for WeatherSnapshot {
    /// Returns an uninitialized `"unknown"` weather snapshot in [`TIMEZONE`].
    fn default() -> Self {
        Self {
            status: String::from("unknown"),
            timezone: String::from(TIMEZONE),
            last_update: None,
            current: None,
            hourly: Vec::new(),
            daily: Vec::new(),
        }
    }
}

impl WeatherSnapshot {
    /// Returns `true` when `current` exists and `last_update` is within [`WEATHER_MAX_STALE_SECS`] (`3 h`).
    #[must_use]
    pub fn is_fresh(&self, now_ts: f64) -> bool {
        self.current.is_some()
            && self
                .last_update
                .is_some_and(|ts| ts <= now_ts + 300.0 && (now_ts - ts) <= WEATHER_MAX_STALE_SECS)
    }

    /// Builds the `weather` field (`CurrentWeather | null`) embedded in `GET /api/v1/state`.
    #[must_use]
    pub fn to_state_summary(&self) -> Value {
        match &self.current {
            Some(cur) => serde_json::to_value(cur).unwrap_or(Value::Null),
            None => Value::Null,
        }
    }

    /// Builds the `state_json` payload persisted under `WEATHER_01` in `state_history`.
    #[must_use]
    pub fn to_history_json(&self) -> Option<Value> {
        let cur = self.current.as_ref()?;
        cur.temperature?;
        serde_json::to_value(cur).ok()
    }

    /// Converts `self.daily` into [`ForecastDayInput`] slices for [`crate::core::heating_forecast`].
    #[must_use]
    pub fn to_forecast_inputs(&self) -> Vec<ForecastDayInput> {
        self.daily
            .iter()
            .map(|d| ForecastDayInput {
                date: d.date.clone(),
                temp_min: d.temp_min,
                temp_max: d.temp_max,
            })
            .collect()
    }
}

// =============================================================================
/// Raw JSON payload returned by Open-Meteo `/v1/forecast`.
#[derive(Debug, Deserialize)]
pub struct OpenMeteoResponse {
    /// IANA timezone string resolved by Open-Meteo when `timezone=auto`.
    pub timezone: Option<String>,
    /// Current weather observation block.
    current: Option<RawCurrentBlock>,
    /// Hourly arrays block.
    hourly: Option<RawHourlyBlock>,
    /// Daily arrays block.
    daily: Option<RawDailyBlock>,
}

// =============================================================================
/// Raw `current` block inside [`OpenMeteoResponse`].
#[derive(Debug, Default, Deserialize)]
struct RawCurrentBlock {
    /// 2-meter air temperature (`°C`).
    temperature_2m: Option<f64>,
    /// Apparent temperature (`°C`).
    apparent_temperature: Option<f64>,
    /// 2-meter relative humidity (`%`).
    relative_humidity_2m: Option<f64>,
    /// 10-meter wind speed (`km/h`).
    wind_speed_10m: Option<f64>,
    /// WMO weather condition code.
    weather_code: Option<i32>,
    /// Daylight indicator (`1` or `0`).
    is_day: Option<u8>,
}

// =============================================================================
/// Raw `hourly` parallel arrays inside [`OpenMeteoResponse`].
#[derive(Debug, Default, Deserialize)]
struct RawHourlyBlock {
    /// ISO local timestamps (`"YYYY-MM-DDTHH:MM"`).
    #[serde(default)]
    time: Vec<String>,
    /// Forecast temperatures (`°C`).
    #[serde(default)]
    temperature_2m: Vec<Option<f64>>,
    /// Forecast WMO weather codes.
    #[serde(default)]
    weather_code: Vec<Option<i32>>,
}

// =============================================================================
/// Raw `daily` parallel arrays inside [`OpenMeteoResponse`].
#[derive(Debug, Default, Deserialize)]
struct RawDailyBlock {
    /// ISO dates (`"YYYY-MM-DD"`).
    #[serde(default)]
    time: Vec<String>,
    /// Daily WMO weather codes.
    #[serde(default)]
    weather_code: Vec<Option<i32>>,
    /// Daily maximum temperatures (`°C`).
    #[serde(default)]
    temperature_2m_max: Vec<Option<f64>>,
    /// Daily minimum temperatures (`°C`).
    #[serde(default)]
    temperature_2m_min: Vec<Option<f64>>,
    /// Daily sunrise timestamps.
    #[serde(default)]
    sunrise: Vec<Option<String>>,
    /// Daily sunset timestamps.
    #[serde(default)]
    sunset: Vec<Option<String>>,
}

// =============================================================================
impl OpenMeteoResponse {
    /// Converts raw Open-Meteo blocks into `(current, hourly, daily)` domain models.
    #[must_use]
    pub fn into_snapshot_parts(
        self,
        tz: Tz,
    ) -> (
        Option<CurrentWeather>,
        Vec<HourlyForecastSlot>,
        Vec<DailyForecastSlot>,
    ) {
        let current = self.current.map(parse_current_block);
        let hourly = self
            .hourly
            .map(|h| parse_hourly_block(&h, tz))
            .unwrap_or_default();
        let daily = self.daily.map(parse_daily_block).unwrap_or_default();
        (current, hourly, daily)
    }
}

// =============================================================================
/// Converts [`RawCurrentBlock`] into psychrometrically enriched [`CurrentWeather`].
fn parse_current_block(raw: RawCurrentBlock) -> CurrentWeather {
    let code = raw.weather_code.unwrap_or(UNKNOWN_WEATHER_CODE);
    let mut cur = CurrentWeather {
        temperature: raw.temperature_2m,
        apparent_temperature: raw.apparent_temperature,
        humidity: raw.relative_humidity_2m,
        dew_point_c: None,
        abs_humidity_gm3: None,
        wind_speed: raw.wind_speed_10m,
        weather_code: code,
        weather_description: wmo_description(code).to_owned(),
        is_day: raw.is_day.unwrap_or(1),
    };
    cur.enrich_psychrometrics();
    cur
}

// =============================================================================
/// Samples up to `HOURLY_FORECAST_SLOTS` 2-hour preview slots starting from current local hour.
fn parse_hourly_block(raw: &RawHourlyBlock, tz: Tz) -> Vec<HourlyForecastSlot> {
    if raw.time.is_empty() {
        return Vec::new();
    }
    let current_iso = Utc::now()
        .with_timezone(&tz)
        .format("%Y-%m-%dT%H")
        .to_string();
    let start_idx = raw
        .time
        .iter()
        .position(|t| t.as_str() >= current_iso.as_str())
        .unwrap_or(0);

    (0..HOURLY_FORECAST_SLOTS)
        .map(|step| start_idx + step * HOURLY_STEP_HOURS)
        .map_while(|idx| build_hourly_slot(raw, idx))
        .collect()
}

// =============================================================================
/// Builds a single [`HourlyForecastSlot`] at `idx`, returning `None` when out of bounds.
fn build_hourly_slot(raw: &RawHourlyBlock, idx: usize) -> Option<HourlyForecastSlot> {
    let ts = raw.time.get(idx)?;
    let code = raw
        .weather_code
        .get(idx)
        .and_then(|&c| c)
        .unwrap_or(UNKNOWN_WEATHER_CODE);
    let time_label = ts
        .rsplit_once('T')
        .map_or_else(|| ts.clone(), |(_, hm)| hm.to_owned());
    Some(HourlyForecastSlot {
        time: time_label,
        temperature: raw.temperature_2m.get(idx).and_then(|&t| t),
        weather_code: code,
        weather_description: wmo_description(code).to_owned(),
    })
}

// =============================================================================
/// Converts [`RawDailyBlock`] parallel arrays into [`DailyForecastSlot`] entries.
fn parse_daily_block(raw: RawDailyBlock) -> Vec<DailyForecastSlot> {
    let mut out = Vec::with_capacity(raw.time.len());
    for (idx, date) in raw.time.into_iter().enumerate() {
        let code = raw
            .weather_code
            .get(idx)
            .and_then(|&c| c)
            .unwrap_or(UNKNOWN_WEATHER_CODE);
        out.push(DailyForecastSlot {
            date,
            weather_code: code,
            weather_description: wmo_description(code).to_owned(),
            temp_max: raw.temperature_2m_max.get(idx).and_then(|&v| v),
            temp_min: raw.temperature_2m_min.get(idx).and_then(|&v| v),
            sunrise: raw.sunrise.get(idx).and_then(Clone::clone),
            sunset: raw.sunset.get(idx).and_then(Clone::clone),
        });
    }
    out
}
