//! MCP tools. Outputs are compact JSON with normalised units (W, kWh, %),
//! shaped for an LLM rather than mirroring the raw endpoints.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use rmcp::{
    ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{Implementation, ServerCapabilities, ServerConfig},
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::client::{ApiError, Client};
use crate::schedule::{
    self, BatteryMode, CHARGE_MAX_RANGE, DAYS, DISCHARGE_MAX_RANGE, Limits, PlanPriority, PlanSlot,
};
use crate::util::{Date, compact, num, round, watts_field};

type ToolResult = Result<String, String>;
type Params = Vec<(&'static str, String)>;

const INSTRUCTIONS: &str = "Solplanet home solar installation (PV + hybrid inverter + battery). \
Sign conventions everywhere: battery_w > 0 = discharging, < 0 = charging; \
grid_w > 0 = importing from the grid, < 0 = exporting. Times are the plant's local time. \
Start with get_realtime for the current state, get_history for curves and energy totals. \
Write tools (if enabled) default to dry_run=true: show the user what will be sent and ask \
before calling again with dry_run=false.";

/// Keys never worth sending to the model (internal keys, map pins, images…).
const NOISE: &[&str] = &[
    "portkey", "apitoken", "token", "password", "picUrl", "pic", "imgUrl", "msg",
];

#[derive(Clone)]
pub struct SolplanetServer {
    client: Arc<Client>,
    tool_router: ToolRouter<Self>,
}

impl SolplanetServer {
    pub fn new(client: Client) -> Self {
        let mut tool_router = Self::read_tools();
        if client.config().allow_write {
            tool_router.merge(Self::write_tools());
        }
        Self {
            client: Arc::new(client),
            tool_router,
        }
    }

    /// Run a tool by name with its arguments as a JSON object and return what an MCP client
    /// would get, without the MCP transport: for `--tool` and for hosts that embed the
    /// library. The write tools answer only when the configuration allows them, as over MCP.
    pub async fn call(&self, name: &str, arguments: &str) -> ToolResult {
        fn parse<T: serde::de::DeserializeOwned>(arguments: &str) -> Result<Parameters<T>, String> {
            serde_json::from_str(arguments)
                .map(Parameters)
                .map_err(|e| format!("arguments: {e}"))
        }
        let write = self.client.config().allow_write;
        match name {
            "get_realtime" => self.get_realtime().await,
            "get_today_summary" => self.get_today_summary().await,
            "get_history" => self.get_history(parse(arguments)?).await,
            "get_battery_config" => self.get_battery_config(parse(arguments)?).await,
            "get_device_status" => self.get_device_status().await,
            "set_time_of_use_plan" if write => self.set_time_of_use_plan(parse(arguments)?).await,
            "set_battery_mode" if write => self.set_battery_mode(parse(arguments)?).await,
            "set_time_of_use_plan" | "set_battery_mode" => Err(format!(
                "tool '{name}' is disabled: the write tools are not enabled"
            )),
            other => Err(format!(
                "unknown tool '{other}' (get_realtime, get_today_summary, get_history, \
                 get_battery_config, get_device_status, set_time_of_use_plan, set_battery_mode)"
            )),
        }
    }
}

fn to_json(v: &Value) -> ToolResult {
    serde_json::to_string(v).map_err(|e| e.to_string())
}

fn err(e: ApiError) -> String {
    e.to_string()
}

fn yes() -> bool {
    true
}

// ---------------------------------------------------------------------------
// Parameters
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Period {
    /// One day, 10-minute power points (aggregated per hour by default).
    Daily,
    /// One ISO week (Monday → Sunday), one energy value per day.
    Week,
    /// One month, one energy value per day.
    Month,
    /// One year, one energy value per month.
    Year,
    /// Whole history, one energy value per year.
    Total,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Resolution {
    /// Hourly energy (kWh) — 24 points, cheap.
    #[default]
    Hour,
    /// Raw 10-minute average power (kW) — 144 points.
    Raw,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct HistoryParams {
    pub period: Period,
    /// Reference date "YYYY-MM-DD" (any day inside the week/month/year). Defaults to today.
    #[serde(default)]
    pub date: Option<String>,
    /// Only for period=daily.
    #[serde(default)]
    pub resolution: Resolution,
    /// Restrict to these series, e.g. ["consumption","supplied","soc"]. Available: ac, dc,
    /// consumption, supplied (grid import), feedIn (grid export), acFeedIn, selfConsumption,
    /// batteryCharge, batteryDischarge, soc (the last five only for daily). Default: all.
    #[serde(default)]
    pub series: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BatteryConfigParams {
    /// Also read the 7 time-of-use day plans and the custom-mode slots (8 extra calls relayed
    /// to the inverter). Default true.
    #[serde(default = "yes")]
    pub include_schedules: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SetPlanParams {
    /// Days to program: "monday".."sunday", or "all", "weekdays", "weekend".
    pub days: Vec<String>,
    /// battery_first (charge priority) or load_first (house priority).
    pub priority: PlanPriority,
    /// 1 to 6 contiguous slots covering 00:00 → 24:00.
    pub slots: Vec<PlanSlot>,
    /// When true (default), validate and return what would be sent without writing anything.
    #[serde(default = "yes")]
    pub dry_run: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SetModeParams {
    pub mode: BatteryMode,
    /// Max state of charge in % (50–100). Unchanged if omitted.
    #[serde(default)]
    pub charge_max: Option<u8>,
    /// Min state of charge (outage reserve) in % (10–45). Unchanged if omitted.
    #[serde(default)]
    pub discharge_max: Option<u8>,
    /// When true (default), validate and return what would be sent without writing anything.
    #[serde(default = "yes")]
    pub dry_run: bool,
}

// ---------------------------------------------------------------------------
// Read tools
// ---------------------------------------------------------------------------

#[tool_router(router = read_tools, vis = "pub")]
impl SolplanetServer {
    /// Current power flows: PV production, house load, battery, grid (all in W) and battery
    /// state of charge. battery_w > 0 = discharging; grid_w > 0 = importing. Cloud data lags
    /// the inverter by a few minutes (see updated_at).
    #[tool(annotations(
        title = "Realtime power flows",
        read_only_hint = true,
        open_world_hint = true
    ))]
    async fn get_realtime(&self) -> ToolResult {
        let s = self.client.station().await.map_err(err)?;
        let f = self
            .client
            .get("/plant/plantDetailFlow", &[("plantId", s.plant_id.clone())])
            .await
            .map_err(err)?;
        to_json(&shape_realtime(&f))
    }

    /// Today's totals and ratios: production (kWh), consumption split (self-consumed / grid /
    /// exported), self-consumption & self-sufficiency rates for day/month/year/total, savings,
    /// configured buy/sell prices and today's weather.
    #[tool(annotations(
        title = "Today's summary",
        read_only_hint = true,
        open_world_hint = true
    ))]
    async fn get_today_summary(&self) -> ToolResult {
        let s = self.client.station().await.map_err(err)?;
        let r = self
            .client
            .get("/plant/detail/international", &[("id", s.plant_id.clone())])
            .await
            .map_err(err)?;
        to_json(&shape_summary(&r))
    }

    /// Production / consumption history. daily: per-hour kWh (or raw 10-min kW) incl. battery
    /// charge/discharge and SOC; week/month: kWh per day; year: kWh per month; total: kWh per
    /// year. Also returns the period totals. Ideal to build a consumption profile.
    #[tool(annotations(
        title = "Energy history",
        read_only_hint = true,
        open_world_hint = true
    ))]
    async fn get_history(&self, Parameters(p): Parameters<HistoryParams>) -> ToolResult {
        let s = self.client.station().await.map_err(err)?;
        let day = match p.date.as_deref() {
            Some(d) => {
                Date::parse(d).ok_or_else(|| format!("invalid date '{d}', expected YYYY-MM-DD"))?
            }
            None => Date::today_local(),
        };
        let (path, date) = match p.period {
            Period::Daily => ("daily", day.to_string()),
            Period::Week => {
                let (mon, sun) = day.week_bounds();
                ("week", format!("{mon},{sun}"))
            }
            Period::Month => ("month", format!("{:04}-{:02}", day.year, day.month)),
            Period::Year => ("year", format!("{:04}", day.year)),
            Period::Total => ("total", format!("{day}T00:00:00")),
        };
        let raw = self
            .client
            .get(
                &format!("/chart/production/international/{path}"),
                &[
                    ("plantId", s.plant_id.clone()),
                    ("isno", String::new()),
                    ("date", date.clone()),
                ],
            )
            .await
            .map_err(err)?;
        to_json(&shape_history(
            &raw,
            p.period,
            &date,
            p.resolution,
            p.series.as_deref(),
        ))
    }

    /// Battery configuration: work mode (self_consumption, backup, custom, time_of_use, simple,
    /// off_grid), charge_max / discharge_max SOC limits, plus the stored time-of-use plan for
    /// each weekday and the custom-mode slots.
    #[tool(annotations(
        title = "Battery configuration",
        read_only_hint = true,
        open_world_hint = true
    ))]
    async fn get_battery_config(
        &self,
        Parameters(p): Parameters<BatteryConfigParams>,
    ) -> ToolResult {
        let s = self.client.station().await.map_err(err)?;
        let detail = self.battery_detail().await.map_err(err)?;
        let mut out = Map::new();
        out.insert("battery".into(), shape_battery_detail(&detail));
        out.insert("inverter_max_power_w".into(), json!(s.max_power_w));
        if p.include_schedules {
            let mut plans = Map::new();
            for (i, day) in DAYS.iter().enumerate() {
                let v = match self
                    .client
                    .remote_read("getchargeplan", &(i + 1).to_string())
                    .await
                {
                    Ok(raw) => schedule::decode_plan(&raw),
                    Err(e) => json!({ "error": e.to_string() }),
                };
                plans.insert((*day).to_owned(), v);
            }
            out.insert("time_of_use_plans".into(), Value::Object(plans));
            let custom = match self.client.remote_read("getdefine", "0").await {
                Ok(raw) => schedule::decode_define(&raw),
                Err(e) => json!({ "error": e.to_string() }),
            };
            out.insert("custom_mode".into(), custom);
        }
        to_json(&Value::Object(out))
    }

    /// Hardware status: inverter (per-MPPT PV strings, per-phase output, battery voltage /
    /// current / SOH), its latest internal temperature, battery modules and active alarms.
    #[tool(annotations(
        title = "Device status and alarms",
        read_only_hint = true,
        open_world_hint = true
    ))]
    async fn get_device_status(&self) -> ToolResult {
        let s = self.client.station().await.map_err(err)?;
        let id = s.plant_id.clone();
        let isno = s.isno.clone();
        let mut out = Map::new();
        let sections: [(&str, &str, Params); 3] = [
            (
                "inverter",
                "/plant/storage/detail/v2",
                vec![("id", id.clone()), ("isno", isno.clone())],
            ),
            (
                "batteries",
                "/plant/batteryList",
                vec![
                    ("current", "1".into()),
                    ("pageSize", "10".into()),
                    ("stationId", id.clone()),
                ],
            ),
            (
                "alarms",
                "/tbinverterstorage/warnOrErrorDetail",
                vec![("stationId", id), ("isno", isno)],
            ),
        ];
        for (name, path, params) in sections {
            let v = match self.client.get(path, &params).await {
                Ok(v) => compact(v, NOISE),
                Err(e) => json!({ "error": e.to_string() }),
            };
            out.insert(name.into(), v);
        }
        // The inverter's temperature is only in the curves of its detail page. Best
        // effort: the status is still worth having without it.
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let curves = [
            ("isno", s.isno.clone()),
            ("id", s.plant_id.clone()),
            ("date", now_ms.to_string()),
        ];
        let latest = match self.client.get("/chart/hyperbola", &curves).await {
            Ok(v) => latest_temperature(&v),
            Err(_) => None,
        };
        if let Some((at, celsius)) = latest {
            out.insert(
                "inverter_temperature".into(),
                json!({ "c": round(celsius, 1), "at": at }),
            );
        }
        to_json(&Value::Object(out))
    }
}

// ---------------------------------------------------------------------------
// Write tools (registered only with SOLPLANET_ALLOW_WRITE=1)
// ---------------------------------------------------------------------------

#[tool_router(router = write_tools, vis = "pub")]
impl SolplanetServer {
    /// Program the time-of-use (TOU) plan for one or more weekdays. Typical use: charge from
    /// the grid during off-peak hours (grid_charge=true, target_soc = SOC to reach), then
    /// discharge to cover the house. Only stores the plan: the battery must be in time_of_use
    /// mode (set_battery_mode) for it to apply. dry_run defaults to true.
    #[tool(annotations(
        title = "Set time-of-use plan",
        read_only_hint = false,
        destructive_hint = true,
        idempotent_hint = true,
        open_world_hint = true
    ))]
    async fn set_time_of_use_plan(&self, Parameters(p): Parameters<SetPlanParams>) -> ToolResult {
        let days = parse_days(&p.days)?;
        let s = self.client.station().await.map_err(err)?.clone();
        let detail = self.battery_detail().await.map_err(err)?;
        let limits = Limits {
            max_power_w: s.max_power_w.unwrap_or(5_000.0),
            soc_min: detail.get("discharge_max").and_then(num).unwrap_or(10.0) as u8,
            soc_max: detail.get("charge_max").and_then(num).unwrap_or(100.0) as u8,
        };
        let plan = schedule::build_plan(&p.slots, limits)?;
        let current_mode = shape_battery_detail(&detail)["mode"].clone();
        let mode_note = (current_mode != json!("time_of_use"))
            .then(|| format!("battery is in {current_mode} mode: call set_battery_mode with mode=time_of_use for the plan to apply"));

        if p.dry_run {
            // One command per day, identical except for `date`: show it once.
            let names: Vec<&str> = days.iter().map(|d| DAYS[usize::from(*d) - 1]).collect();
            return to_json(&compact(
                json!({
                    "dry_run": true,
                    "would_send": {
                        "action": "setchargeplan",
                        "days": names,
                        "cmd": schedule::plan_cmd(days[0], p.priority, plan),
                        "note": "one call per day, `date` = 1 (monday) .. 7 (sunday)",
                    },
                    "warning": mode_note,
                }),
                &[],
            ));
        }

        let mut results = Map::new();
        for d in &days {
            let name = DAYS[usize::from(*d) - 1];
            let cmd = schedule::plan_cmd(*d, p.priority, plan.clone());
            let res = match self
                .client
                .remote_write("setchargeplan", &cmd, &[("plantId", s.plant_id.clone())])
                .await
            {
                Ok(_) => match self
                    .client
                    .remote_read("getchargeplan", &d.to_string())
                    .await
                {
                    Ok(raw) => json!({ "written": true, "read_back": schedule::decode_plan(&raw) }),
                    Err(e) => json!({ "written": true, "read_back_error": e.to_string() }),
                },
                Err(e) => json!({ "written": false, "error": e.to_string() }),
            };
            results.insert(name.to_owned(), res);
        }
        to_json(&compact(
            json!({ "dry_run": false, "days": results, "warning": mode_note }),
            &[],
        ))
    }

    /// Change the battery work mode and/or its SOC limits (charge_max 50–100 %, discharge_max
    /// 10–45 % = outage reserve). Reads the current config first and only changes these fields.
    /// dry_run defaults to true.
    #[tool(annotations(
        title = "Set battery mode",
        read_only_hint = false,
        destructive_hint = true,
        idempotent_hint = true,
        open_world_hint = true
    ))]
    async fn set_battery_mode(&self, Parameters(p): Parameters<SetModeParams>) -> ToolResult {
        let detail = self.battery_detail().await.map_err(err)?;
        let cmd = build_battery_cmd(&detail, p.mode, p.charge_max, p.discharge_max)?;
        let before = shape_battery_detail(&detail);
        if p.dry_run {
            return to_json(&json!({
                "dry_run": true,
                "current": before,
                "would_send": { "action": "setbattery", "cmd": cmd },
            }));
        }
        self.client
            .remote_write("setbattery", &cmd, &[])
            .await
            .map_err(err)?;
        let after = match self.battery_detail().await {
            Ok(d) => shape_battery_detail(&d),
            Err(e) => json!({ "read_back_error": e.to_string() }),
        };
        to_json(&json!({ "dry_run": false, "before": before, "after": after }))
    }
}

impl SolplanetServer {
    async fn battery_detail(&self) -> Result<Value, ApiError> {
        let s = self.client.station().await?;
        self.client
            .get(
                "/plant/battery/detail",
                &[("isno", s.isno.clone()), ("stationId", s.plant_id.clone())],
            )
            .await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for SolplanetServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "mcp-solplanet",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(INSTRUCTIONS)
    }
}

// ---------------------------------------------------------------------------
// Shaping (pure functions, unit-tested)
// ---------------------------------------------------------------------------

fn shape_realtime(f: &Value) -> Value {
    let battery = watts_field(f, "battery");
    let grid = watts_field(f, "grid");
    json!({
        "updated_at": f.get("lastUpdateTime"),
        "pv_w": watts_field(f, "pv"),
        "load_w": watts_field(f, "load"),
        "battery_w": battery,
        "battery_state": battery.map(|b| state(b, "discharging", "charging")),
        "grid_w": grid,
        "grid_state": grid.map(|g| state(g, "importing", "exporting")),
        "soc_pct": f.get("soc").and_then(num),
    })
}

fn state(w: f64, positive: &'static str, negative: &'static str) -> &'static str {
    if w > 10.0 {
        positive
    } else if w < -10.0 {
        negative
    } else {
        "idle"
    }
}

fn shape_summary(r: &Value) -> Value {
    let d = r.get("detail").unwrap_or(r);
    let pick = |k: &str| d.get(k).cloned().unwrap_or(Value::Null);
    compact(
        json!({
            "power_w": d.get("ePower").and_then(num),
            "production_today_kwh": d.get("eToday").and_then(num),
            "production_total_kwh": d.get("eTotal").and_then(num),
            "production_today": pick("dailyProduction"),
            "consumption_today": pick("dailyConsumption"),
            "rates_pct": {
                "day": pick("dayRate"),
                "month": pick("monthRate"),
                "year": pick("yearRate"),
                "total": pick("totalRate"),
            },
            "savings": pick("savings"),
            "price_buy_per_kwh": d.get("buyxs").and_then(num),
            "price_sell_per_kwh": d.get("gainxs").and_then(num),
            "pv_capacity": pick("totalpower"),
            "timezone": pick("timezone"),
            "weather": r.get("weather").or_else(|| d.get("weather")).cloned(),
        }),
        NOISE,
    )
}

/// Parse every value of a series to `Option<f64>`.
fn series_values(v: &Value) -> Vec<Option<f64>> {
    v.as_array()
        .map(|a| a.iter().map(num).collect())
        .unwrap_or_default()
}

fn totals(v: Option<&Value>) -> Value {
    match v.and_then(Value::as_object) {
        Some(o) => Value::Object(
            o.iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        num(v).map_or(Value::Null, |x| json!(round(x, 2))),
                    )
                })
                .collect(),
        ),
        None => Value::Null,
    }
}

/// The last point of the `temperature` curve of `/chart/hyperbola`:
/// `{"temperature": {"x": ["00:05", …], "y": [[21.5, …]]}}`, with its time of day.
fn latest_temperature(curves: &Value) -> Option<(String, f64)> {
    let curve = curves.get("data").unwrap_or(curves).get("temperature")?;
    let x = curve.get("x")?.as_array()?;
    let y = curve.get("y")?.as_array()?.first()?.as_array()?;
    x.iter()
        .zip(y)
        .rev()
        .find_map(|(at, value)| Some((at.as_str()?.to_owned(), num(value)?)))
}

fn shape_history(
    raw: &Value,
    period: Period,
    date: &str,
    resolution: Resolution,
    only: Option<&[String]>,
) -> Value {
    let x: Vec<String> = raw
        .get("x")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let hourly = period == Period::Daily && resolution == Resolution::Hour;
    let mut series = Map::new();
    if let Some(data) = raw.get("data").and_then(Value::as_object) {
        for (name, values) in data {
            if only.is_some_and(|o| !o.iter().any(|s| s.eq_ignore_ascii_case(name))) {
                continue;
            }
            let vals = series_values(values);
            let vals = if hourly {
                to_hourly(&x, &vals, name == "soc")
            } else {
                vals
            };
            let vals: Vec<Value> = vals
                .into_iter()
                .map(|v| v.map_or(Value::Null, |x| json!(round(x, 2))))
                .collect();
            series.insert(name.clone(), Value::Array(vals));
        }
    }
    let (x, unit) = if hourly {
        (
            (0..24).map(|h| format!("{h:02}:00")).collect(),
            "kWh per hour (soc: % at end of hour)".to_owned(),
        )
    } else {
        let unit = raw
            .get("unit")
            .and_then(Value::as_str)
            .unwrap_or("kWh")
            .to_owned();
        let unit = if period == Period::Daily {
            format!("{unit} (10-min average power)")
        } else {
            unit
        };
        (x, unit)
    };
    json!({
        "period": period_name(period),
        "date": date,
        "unit": unit,
        "totals_kwh": compact(json!({
            "production": totals(raw.get("productionData")),
            "consumption": totals(raw.get("consumptionData")),
        }), &[]),
        "x": x,
        "series": series,
    })
}

fn period_name(p: Period) -> &'static str {
    match p {
        Period::Daily => "daily",
        Period::Week => "week",
        Period::Month => "month",
        Period::Year => "year",
        Period::Total => "total",
    }
}

/// Fold 10-minute kW points into 24 hourly kWh values (mean power × 1 h).
/// For SOC, keep the last known value of each hour instead.
fn to_hourly(x: &[String], vals: &[Option<f64>], last: bool) -> Vec<Option<f64>> {
    let mut buckets: Vec<Vec<f64>> = vec![Vec::new(); 24];
    for (i, v) in vals.iter().enumerate() {
        let hour = x
            .get(i)
            .and_then(|t| t.split(':').next())
            .and_then(|h| h.parse::<usize>().ok())
            .unwrap_or(i / 6);
        if let (Some(v), Some(b)) = (v, buckets.get_mut(hour)) {
            b.push(*v);
        }
    }
    buckets
        .into_iter()
        .map(|b| match (b.is_empty(), last) {
            (true, _) => None,
            (false, true) => b.last().copied(),
            (false, false) => Some(b.iter().sum::<f64>() / b.len() as f64),
        })
        .collect()
}

fn shape_battery_detail(d: &Value) -> Value {
    let mod_r = d.get("mod_r").and_then(num).unwrap_or(-1.0) as i64;
    let typ = d.get("type").and_then(num).unwrap_or(-1.0) as i64;
    json!({
        "mode": BatteryMode::describe(mod_r, typ),
        "charge_max_pct": d.get("charge_max").and_then(num),
        "discharge_max_pct": d.get("discharge_max").and_then(num),
        "modules": d.get("num").and_then(num),
        "raw": { "mod_r": d.get("mod_r"), "type": d.get("type") },
    })
}

/// Read-modify-write: keep brand/model/module count exactly as the inverter reports them.
fn build_battery_cmd(
    detail: &Value,
    mode: BatteryMode,
    charge_max: Option<u8>,
    discharge_max: Option<u8>,
) -> Result<Value, String> {
    const KEYS: [&str; 7] = [
        "mod_r",
        "type",
        "muf",
        "mod",
        "num",
        "charge_max",
        "discharge_max",
    ];
    let mut cmd = Map::new();
    for k in KEYS {
        let v = detail.get(k).and_then(num).ok_or_else(|| {
            format!("battery/detail has no numeric '{k}', refusing to write a partial config")
        })?;
        cmd.insert(k.into(), json!(v as i64));
    }
    let (mod_r, typ) = mode.codes();
    cmd.insert("mod_r".into(), json!(mod_r));
    cmd.insert("type".into(), json!(typ));
    if let Some(c) = charge_max {
        check_range("charge_max", c, CHARGE_MAX_RANGE)?;
        cmd.insert("charge_max".into(), json!(c));
    }
    if let Some(d) = discharge_max {
        check_range("discharge_max", d, DISCHARGE_MAX_RANGE)?;
        cmd.insert("discharge_max".into(), json!(d));
    }
    Ok(Value::Object(cmd))
}

fn check_range(name: &str, v: u8, (lo, hi): (u8, u8)) -> Result<(), String> {
    if (lo..=hi).contains(&v) {
        Ok(())
    } else {
        Err(format!("{name} must be between {lo} and {hi} %, got {v}"))
    }
}

/// "monday".."sunday" / "all" / "weekdays" / "weekend" → API day numbers 1..=7.
fn parse_days(days: &[String]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    for d in days {
        let d = d.trim().to_ascii_lowercase();
        let range: Vec<u8> = match d.as_str() {
            "all" | "everyday" | "every_day" => (1..=7).collect(),
            "weekdays" => (1..=5).collect(),
            "weekend" => vec![6, 7],
            _ => match DAYS
                .iter()
                .position(|n| *n == d || n.starts_with(&d) && d.len() >= 3)
            {
                Some(i) => vec![i as u8 + 1],
                None => return Err(format!("unknown day '{d}'")),
            },
        };
        for n in range {
            if !out.contains(&n) {
                out.push(n);
            }
        }
    }
    if out.is_empty() {
        return Err("days must not be empty".into());
    }
    out.sort_unstable();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn realtime_is_normalised() {
        let f = json!({
            "pv": 310.0, "pv_u": "W", "load": 3.964, "load_u": "kW",
            "battery": 3.634, "battery_u": "kW", "grid": 20.0, "grid_u": "W",
            "soc": "11", "lastUpdateTime": "2026-11-29 08:23:08"
        });
        let r = shape_realtime(&f);
        assert_eq!(r["load_w"], 3964.0);
        assert_eq!(r["battery_w"], 3634.0);
        assert_eq!(r["battery_state"], "discharging");
        assert_eq!(r["grid_state"], "importing");
        assert_eq!(r["soc_pct"], 11.0);
    }

    #[test]
    fn daily_history_folds_to_hours() {
        let x: Vec<String> = (0..144)
            .map(|i| format!("{:02}:{:02}", i / 6, (i % 6) * 10))
            .collect();
        let cons: Vec<Value> = (0..144)
            .map(|i| json!(if i < 6 { "2" } else { "1" }))
            .collect();
        let soc: Vec<Value> = (0..144).map(|i| json!(i.to_string())).collect();
        let raw = json!({
            "x": x, "unit": "kW",
            "productionData": {"dc": "50.6"},
            "consumptionData": {"consumption": 41.74},
            "data": {"consumption": cons, "soc": soc, "ac": vec![json!(""); 144]}
        });
        let h = shape_history(&raw, Period::Daily, "2026-11-28", Resolution::Hour, None);
        assert_eq!(h["x"].as_array().unwrap().len(), 24);
        assert_eq!(h["series"]["consumption"][0], 2.0);
        assert_eq!(h["series"]["consumption"][1], 1.0);
        assert_eq!(h["series"]["soc"][0], 5.0);
        assert_eq!(h["series"]["ac"][0], Value::Null);
        assert_eq!(h["totals_kwh"]["production"]["dc"], 50.6);

        let only = vec!["soc".to_owned()];
        let f = shape_history(&raw, Period::Daily, "d", Resolution::Raw, Some(&only));
        assert_eq!(f["series"].as_object().unwrap().len(), 1);
        assert_eq!(f["series"]["soc"].as_array().unwrap().len(), 144);
    }

    #[test]
    fn battery_cmd_is_read_modify_write() {
        let d = json!({"mod_r": 2, "type": 1, "muf": 5, "mod": 9, "num": 6, "charge_max": 100, "discharge_max": 10});
        let c = build_battery_cmd(&d, BatteryMode::TimeOfUse, None, Some(20)).unwrap();
        assert_eq!(
            c,
            json!({"mod_r": 5, "type": 1, "muf": 5, "mod": 9, "num": 6, "charge_max": 100, "discharge_max": 20})
        );
        assert!(build_battery_cmd(&d, BatteryMode::Backup, Some(40), None).is_err());
        assert!(build_battery_cmd(&d, BatteryMode::Backup, None, Some(50)).is_err());
        assert!(build_battery_cmd(&json!({"mod_r": 2}), BatteryMode::Backup, None, None).is_err());
        assert_eq!(shape_battery_detail(&d)["mode"], "self_consumption");
    }

    #[tokio::test]
    async fn call_refuses_unknown_and_disabled_tools() {
        // Neither answer needs the network: the dispatch decides before any request.
        let server = SolplanetServer::new(Client::new(crate::config::Config::default()).unwrap());
        let e = server.call("nope", "{}").await.unwrap_err();
        assert!(e.contains("unknown tool 'nope'"), "{e}");
        let e = server.call("set_battery_mode", "{}").await.unwrap_err();
        assert!(e.contains("not enabled"), "{e}");
        let e = server.call("get_history", "{").await.unwrap_err();
        assert!(e.starts_with("arguments:"), "{e}");
    }

    #[test]
    fn days_are_parsed() {
        assert_eq!(
            parse_days(&["weekdays".into(), "sun".into()]).unwrap(),
            vec![1, 2, 3, 4, 5, 7]
        );
        assert_eq!(parse_days(&["all".into()]).unwrap().len(), 7);
        assert!(parse_days(&["funday".into()]).is_err());
        assert!(parse_days(&[]).is_err());
    }

    #[test]
    fn latest_temperature_skips_the_empty_points() {
        let curves = json!({"data": {"temperature": {
            "unit": "°C",
            "x": ["00:05", "00:10", "00:15"],
            "y": [[21.5, "22.25", null]]
        }}});
        assert_eq!(
            latest_temperature(&curves),
            Some(("00:10".to_owned(), 22.25))
        );
        let bare = json!({"temperature": {"x": ["00:05"], "y": [[21.5]]}});
        assert_eq!(latest_temperature(&bare), Some(("00:05".to_owned(), 21.5)));
        assert_eq!(
            latest_temperature(&json!({"temperature": {"x": [], "y": []}})),
            None
        );
        assert_eq!(latest_temperature(&json!(null)), None);
    }
}
