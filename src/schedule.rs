//! Battery work modes, time-of-use charge plans and "custom mode" slots:
//! decoding the cloud's raw encodings into something readable, and validating
//! user input before anything is sent to the inverter.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::util::num;

pub const DAYS: [&str; 7] = [
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
];
/// Day keys used by `getdefine` / `setdefine` (typos are the API's, keep them).
const DEFINE_KEYS: [&str; 7] = ["Mon", "Tus", "Wen", "Thu", "Fri", "Sat", "Sun"];

pub const CHARGE_MAX_RANGE: (u8, u8) = (50, 100);
pub const DISCHARGE_MAX_RANGE: (u8, u8) = (10, 45);

/// Battery work mode, as `(mod_r, type)` in `battery/detail` / `setbattery`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BatteryMode {
    /// Load > battery > grid (default).
    SelfConsumption,
    /// Battery kept full for outages: battery > load > grid.
    Backup,
    /// Weekly charge/discharge slots (`setdefine`).
    Custom,
    /// Per-weekday time-of-use plan (`setchargeplan`).
    TimeOfUse,
    /// Off-grid: load > battery.
    OffGrid,
}

impl BatteryMode {
    pub fn codes(self) -> (i64, i64) {
        match self {
            BatteryMode::SelfConsumption => (2, 1),
            BatteryMode::Backup => (3, 1),
            BatteryMode::Custom => (4, 1),
            BatteryMode::TimeOfUse => (5, 1),
            BatteryMode::OffGrid => (1, 2),
        }
    }

    /// Human name for any `(mod_r, type)` pair, including ones we don't let you set.
    pub fn describe(mod_r: i64, typ: i64) -> &'static str {
        match (mod_r, typ) {
            (2, 1) => "self_consumption",
            (3, 1) => "backup",
            (4, 1) => "custom",
            (5, 1) => "time_of_use",
            (6, 1) => "simple",
            (1, 2) => "off_grid",
            _ => "unknown",
        }
    }
}

/// Which side the time-of-use plan prioritises.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlanPriority {
    BatteryFirst,
    LoadFirst,
}

impl PlanPriority {
    fn code(self) -> i64 {
        match self {
            PlanPriority::BatteryFirst => 1,
            PlanPriority::LoadFirst => 2,
        }
    }

    fn describe(code: i64) -> &'static str {
        match code {
            1 => "battery_first",
            2 => "load_first",
            _ => "unset",
        }
    }
}

/// One time-of-use slot. Slots must cover 00:00 → 24:00 contiguously.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PlanSlot {
    /// Start, "HH:MM", 5-minute steps. The first slot starts at "00:00".
    pub start: String,
    /// End, "HH:MM", 5-minute steps. The last slot ends at "24:00".
    pub end: String,
    /// Allow charging the battery from the grid during this slot.
    pub grid_charge: bool,
    /// Charge/discharge power limit in watts (≤ inverter max power).
    pub power_w: u32,
    /// Target state of charge in %, between the battery's discharge_max and charge_max.
    pub target_soc: u8,
}

/// Limits a plan is validated against.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_power_w: f64,
    pub soc_min: u8,
    pub soc_max: u8,
}

fn parse_hhmm(s: &str, allow_24: bool) -> Result<u32, String> {
    let (h, m) = s
        .trim()
        .split_once(':')
        .ok_or_else(|| format!("'{s}' is not HH:MM"))?;
    let h: u32 = h.parse().map_err(|_| format!("'{s}' is not HH:MM"))?;
    let m: u32 = m.parse().map_err(|_| format!("'{s}' is not HH:MM"))?;
    let total = h * 60 + m;
    if m >= 60 || total > 24 * 60 || (total == 24 * 60 && !allow_24) {
        return Err(format!("'{s}' is out of range"));
    }
    if m % 5 != 0 {
        return Err(format!("'{s}': minutes must be a multiple of 5"));
    }
    Ok(total)
}

/// Validate slots and build the raw `plan` array expected by `setchargeplan`.
pub fn build_plan(slots: &[PlanSlot], limits: Limits) -> Result<Vec<Value>, String> {
    if slots.is_empty() || slots.len() > 6 {
        return Err(format!("a plan needs 1 to 6 slots, got {}", slots.len()));
    }
    let mut expected_start = 0;
    let mut raw = Vec::with_capacity(slots.len());
    for (i, s) in slots.iter().enumerate() {
        let n = i + 1;
        let start = parse_hhmm(&s.start, false).map_err(|e| format!("slot {n}: {e}"))?;
        let end = parse_hhmm(&s.end, true).map_err(|e| format!("slot {n}: {e}"))?;
        if start != expected_start {
            return Err(format!(
                "slot {n} starts at {} but must start at {:02}:{:02} (slots must be contiguous from 00:00)",
                s.start,
                expected_start / 60,
                expected_start % 60
            ));
        }
        if end <= start {
            return Err(format!(
                "slot {n}: end {} must be after start {}",
                s.end, s.start
            ));
        }
        if s.power_w == 0 || f64::from(s.power_w) > limits.max_power_w {
            return Err(format!(
                "slot {n}: power_w must be in 1..={} W, got {}",
                limits.max_power_w, s.power_w
            ));
        }
        if s.target_soc < limits.soc_min || s.target_soc > limits.soc_max {
            return Err(format!(
                "slot {n}: target_soc must be between {}% (discharge_max) and {}% (charge_max), got {}%",
                limits.soc_min, limits.soc_max, s.target_soc
            ));
        }
        raw.push(json!({
            "s": fmt_hhmm(start),
            "e": fmt_hhmm(end),
            "g": i64::from(s.grid_charge),
            "p": s.power_w,
            "o": s.target_soc,
        }));
        expected_start = end;
    }
    if expected_start != 24 * 60 {
        return Err(format!(
            "the last slot ends at {} but must end at 24:00",
            slots.last().map(|s| s.end.as_str()).unwrap_or("?")
        ));
    }
    Ok(raw)
}

/// Full `cmd` for `setchargeplan`.
pub fn plan_cmd(day: u8, priority: PlanPriority, plan: Vec<Value>) -> Value {
    json!({ "date": day, "mode": priority.code(), "plan": plan })
}

fn fmt_hhmm(minutes: u32) -> String {
    format!("{:02}:{:02}", minutes / 60, minutes % 60)
}

/// Decode a `getchargeplan` answer.
pub fn decode_plan(raw: &Value) -> Value {
    let mode = raw.get("mode").and_then(num).unwrap_or(0.0) as i64;
    let slots: Vec<Value> = raw
        .get("plan")
        .and_then(Value::as_array)
        .map(|plan| {
            plan.iter()
                .map(|s| {
                    json!({
                        "start": s.get("s"),
                        "end": s.get("e"),
                        "grid_charge": s.get("g").and_then(num).is_some_and(|g| g != 0.0),
                        "power_w": s.get("p").and_then(num),
                        "target_soc": s.get("o").and_then(num),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    json!({ "priority": PlanPriority::describe(mode), "slots": slots })
}

/// Decode one packed custom-mode slot: hex `HH mm DD TT`, DD = duration in minutes,
/// TT = 02 charge / 03 discharge. `0` is an empty slot.
pub fn decode_define_slot(n: u64) -> Option<Value> {
    if n == 0 {
        return None;
    }
    let h = (n >> 24) & 0xff;
    let m = (n >> 16) & 0xff;
    let minutes = (n >> 8) & 0xff;
    let action = match n & 0xff {
        2 => "charge",
        3 => "discharge",
        _ => "unknown",
    };
    Some(json!({ "start": format!("{h:02}:{m:02}"), "duration_min": minutes, "action": action }))
}

/// Decode a `getdefine` answer into per-day slot lists.
pub fn decode_define(raw: &Value) -> Value {
    let mut days = serde_json::Map::new();
    for (key, day) in DEFINE_KEYS.iter().zip(DAYS) {
        let slots: Vec<Value> = raw
            .get(*key)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_u64())
                    .filter_map(decode_define_slot)
                    .collect()
            })
            .unwrap_or_default();
        if !slots.is_empty() {
            days.insert(day.to_owned(), Value::Array(slots));
        }
    }
    json!({
        "charge_power_w": raw.get("Pin"),
        "discharge_power_w": raw.get("Pout"),
        "days": days,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: Limits = Limits {
        max_power_w: 20_000.0,
        soc_min: 10,
        soc_max: 100,
    };

    fn slot(start: &str, end: &str, soc: u8) -> PlanSlot {
        PlanSlot {
            start: start.into(),
            end: end.into(),
            grid_charge: false,
            power_w: 5000,
            target_soc: soc,
        }
    }

    #[test]
    fn builds_a_valid_two_slot_plan() {
        let mut night = slot("00:00", "06:00", 80);
        night.grid_charge = true;
        let plan = build_plan(&[night, slot("06:00", "24:00", 10)], LIMITS).unwrap();
        assert_eq!(
            plan[0],
            json!({"s": "00:00", "e": "06:00", "g": 1, "p": 5000, "o": 80})
        );
        assert_eq!(plan[1]["e"], "24:00");
        let cmd = plan_cmd(1, PlanPriority::BatteryFirst, plan);
        assert_eq!(cmd["mode"], 1);
        assert_eq!(cmd["date"], 1);
    }

    #[test]
    fn rejects_gaps_overlaps_and_partial_days() {
        assert!(
            build_plan(
                &[slot("00:00", "06:00", 50), slot("07:00", "24:00", 50)],
                LIMITS
            )
            .unwrap_err()
            .contains("contiguous")
        );
        assert!(build_plan(&[slot("01:00", "24:00", 50)], LIMITS).is_err());
        assert!(
            build_plan(&[slot("00:00", "23:00", 50)], LIMITS)
                .unwrap_err()
                .contains("24:00")
        );
        assert!(build_plan(&[slot("00:00", "00:00", 50)], LIMITS).is_err());
    }

    #[test]
    fn rejects_bad_times_power_and_soc() {
        assert!(build_plan(&[slot("00:00", "24:03", 50)], LIMITS).is_err());
        assert!(build_plan(&[slot("00:00", "25:00", 50)], LIMITS).is_err());
        assert!(
            build_plan(&[slot("00:00", "24:00", 5)], LIMITS)
                .unwrap_err()
                .contains("target_soc")
        );
        let mut s = slot("00:00", "24:00", 50);
        s.power_w = 30_000;
        assert!(build_plan(&[s], LIMITS).unwrap_err().contains("power_w"));
        let seven: Vec<_> = (0..7).map(|_| slot("00:00", "24:00", 50)).collect();
        assert!(build_plan(&seven, LIMITS).is_err());
    }

    #[test]
    fn decodes_custom_mode_slots_from_the_docs() {
        assert_eq!(
            decode_define_slot(184_595_458).unwrap(),
            json!({"start": "11:00", "duration_min": 180, "action": "charge"})
        );
        assert_eq!(
            decode_define_slot(285_258_755).unwrap(),
            json!({"start": "17:00", "duration_min": 180, "action": "discharge"})
        );
        assert!(decode_define_slot(0).is_none());
        let d =
            decode_define(&json!({"Pin": 3000, "Pout": 3000, "Mon": [184595458, 0], "Tus": [0]}));
        assert_eq!(d["days"]["monday"][0]["action"], "charge");
        assert!(d["days"].get("tuesday").is_none());
    }

    #[test]
    fn decodes_charge_plans_and_modes() {
        let p = decode_plan(
            &json!({"mode": 1, "date": 1, "plan": [{"s": "00:00", "e": "24:00", "g": 1, "p": 5000, "o": 80}]}),
        );
        assert_eq!(p["priority"], "battery_first");
        assert_eq!(p["slots"][0]["grid_charge"], true);
        assert_eq!(
            decode_plan(&json!({"mode": 0, "plan": []}))["priority"],
            "unset"
        );
        assert_eq!(BatteryMode::describe(2, 1), "self_consumption");
        assert_eq!(BatteryMode::TimeOfUse.codes(), (5, 1));
    }
}
