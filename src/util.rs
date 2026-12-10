//! Small helpers: lenient number parsing, power unit normalisation, JSON
//! compaction and local-date arithmetic (no chrono, on purpose).

use serde_json::{Map, Value};

/// Parse a JSON value that the Solplanet API may send either as a number or
/// as a numeric string (`"11"`, `"3.64"`). Returns `None` for anything else.
pub fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Round to `digits` decimals, so the LLM does not get `0.30000000000000004`.
pub fn round(x: f64, digits: i32) -> f64 {
    let p = 10f64.powi(digits);
    (x * p).round() / p
}

/// Convert a power value expressed in `unit` (`W`, `kW`, `MW`, case-insensitive)
/// to watts. Unknown or missing units are assumed to be watts.
pub fn to_watts(value: f64, unit: Option<&str>) -> f64 {
    match unit.map(|u| u.trim().to_ascii_lowercase()) {
        Some(u) if u == "kw" => value * 1_000.0,
        Some(u) if u == "mw" => value * 1_000_000.0,
        _ => value,
    }
}

/// Read `obj[key]` as a power in watts, using the sibling `obj[key + "_u"]` unit field.
pub fn watts_field(obj: &Value, key: &str) -> Option<f64> {
    let v = num(obj.get(key)?)?;
    let unit = obj.get(format!("{key}_u")).and_then(Value::as_str);
    Some(round(to_watts(v, unit), 0))
}

/// Recursively drop nulls, empty strings, empty arrays/objects and the given
/// keys. Cuts the token cost of the cloud's verbose objects considerably.
pub fn compact(v: Value, drop_keys: &[&str]) -> Value {
    match v {
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                if drop_keys.contains(&k.as_str()) {
                    continue;
                }
                let v = compact(v, drop_keys);
                if !is_empty(&v) {
                    out.insert(k, v);
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|v| compact(v, drop_keys))
                .filter(|v| !is_empty(v))
                .collect(),
        ),
        other => other,
    }
}

fn is_empty(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        _ => false,
    }
}

/// Depth-first search for the first string-or-number value stored under one of `keys`.
pub fn find_scalar(v: &Value, keys: &[&str]) -> Option<String> {
    match v {
        Value::Object(map) => {
            for k in keys {
                match map.get(*k) {
                    Some(Value::String(s)) if !s.is_empty() => return Some(s.clone()),
                    Some(Value::Number(n)) => return Some(n.to_string()),
                    _ => {}
                }
            }
            map.values().find_map(|v| find_scalar(v, keys))
        }
        Value::Array(items) => items.iter().find_map(|v| find_scalar(v, keys)),
        _ => None,
    }
}

/// A civil (proleptic Gregorian) date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Date {
    pub year: i64,
    pub month: u32,
    pub day: u32,
}

/// The current local date and time of day, in the process' time zone (honours `TZ`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalNow {
    pub today: Date,
    /// Minutes since local midnight.
    pub minutes: u32,
}

impl LocalNow {
    pub fn get() -> Self {
        // SAFETY: localtime_r only writes into the tm struct we own.
        unsafe {
            let now = libc::time(std::ptr::null_mut());
            let mut tm: libc::tm = std::mem::zeroed();
            libc::localtime_r(&now, &mut tm);
            LocalNow {
                today: Date {
                    year: i64::from(tm.tm_year) + 1900,
                    month: (tm.tm_mon + 1) as u32,
                    day: tm.tm_mday as u32,
                },
                minutes: (tm.tm_hour * 60 + tm.tm_min) as u32,
            }
        }
    }
}

impl Date {
    /// Today in the process' local time zone (honours `TZ`).
    pub fn today_local() -> Self {
        LocalNow::get().today
    }

    /// Parse `YYYY-MM-DD`.
    pub fn parse(s: &str) -> Option<Self> {
        let mut it = s.trim().splitn(3, '-');
        let year = it.next()?.parse().ok()?;
        let month: u32 = it.next()?.parse().ok()?;
        let day: u32 = it.next()?.parse().ok()?;
        let d = Date { year, month, day };
        ((1..=12).contains(&month) && day >= 1 && day <= d.days_in_month()).then_some(d)
    }

    fn days_in_month(&self) -> u32 {
        match self.month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            _ if (self.year % 4 == 0 && self.year % 100 != 0) || self.year % 400 == 0 => 29,
            _ => 28,
        }
    }

    /// Days since 1970-01-01 (Howard Hinnant's `days_from_civil`).
    pub fn to_days(self) -> i64 {
        let y = if self.month <= 2 {
            self.year - 1
        } else {
            self.year
        };
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let m = i64::from(self.month);
        let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(self.day) - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }

    /// Inverse of [`Date::to_days`].
    pub fn from_days(z: i64) -> Self {
        let z = z + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        let year = yoe + era * 400 + i64::from(month <= 2);
        Date { year, month, day }
    }

    /// ISO weekday, 1 = Monday … 7 = Sunday.
    pub fn iso_weekday(self) -> u32 {
        // 1970-01-01 was a Thursday (ISO 4).
        ((self.to_days() + 3).rem_euclid(7) + 1) as u32
    }

    /// Monday and Sunday of the ISO week containing this date.
    pub fn week_bounds(self) -> (Date, Date) {
        let monday = self.to_days() - i64::from(self.iso_weekday() - 1);
        (Date::from_days(monday), Date::from_days(monday + 6))
    }
}

impl std::fmt::Display for Date {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_numbers_and_numeric_strings() {
        assert_eq!(num(&json!(3.5)), Some(3.5));
        assert_eq!(num(&json!("11")), Some(11.0));
        assert_eq!(num(&json!("n/a")), None);
        assert_eq!(num(&json!(null)), None);
    }

    #[test]
    fn normalises_units_to_watts() {
        let flow = json!({"pv": 310.0, "pv_u": "W", "load": 3.964, "load_u": "kW"});
        assert_eq!(watts_field(&flow, "pv"), Some(310.0));
        assert_eq!(watts_field(&flow, "load"), Some(3964.0));
        assert_eq!(watts_field(&flow, "missing"), None);
    }

    #[test]
    fn compacts_noise_away() {
        let v = json!({"a": null, "b": "", "c": [], "d": {"e": null}, "portkey": "secret", "f": 0});
        assert_eq!(compact(v, &["portkey"]), json!({"f": 0}));
    }

    #[test]
    fn finds_nested_scalars() {
        let v = json!({"result": {"records": [{"isno": "UR020K", "id": 1234567}]}});
        assert_eq!(find_scalar(&v, &["isno"]).as_deref(), Some("UR020K"));
        assert_eq!(find_scalar(&v, &["id"]).as_deref(), Some("1234567"));
    }

    #[test]
    fn date_roundtrip_and_weeks() {
        let d = Date::parse("2026-11-29").unwrap();
        assert_eq!(Date::from_days(d.to_days()), d);
        assert_eq!(d.iso_weekday(), 7); // Sunday
        let (mon, sun) = d.week_bounds();
        assert_eq!(mon.to_string(), "2026-11-23");
        assert_eq!(sun.to_string(), "2026-11-29");
        assert_eq!(Date::parse("2024-02-29").unwrap().iso_weekday(), 4);
        assert!(Date::parse("2026-02-29").is_none());
        assert!(Date::parse("2026-13-01").is_none());
    }
}
