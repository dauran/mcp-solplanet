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
use crate::util::{Date, LocalNow, compact, num, round, to_watts, watts_field};

type ToolResult = Result<String, String>;
type Params = Vec<(&'static str, String)>;
type Shape = fn(&Value) -> Value;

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
    /// Restrict to these series, e.g. ["consumption","supplied","soc"]. Available: dc (PV),
    /// ac (inverter AC output), consumption, supplied (grid import), feedIn (grid export),
    /// acFeedIn, selfConsumption, batteryCharge, batteryDischarge, soc (the last five only for
    /// daily). Default: all. totals_kwh is always complete.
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

    /// Production / consumption history. daily: hourly kWh (default; x "09:00" = 09:00–10:00)
    /// or raw 10-min average power in kW (x "09:00" = 09:00–09:10, mean of the 5-min samples
    /// received in that slot), incl. battery charge/discharge and SOC; week/month: kWh per day;
    /// year: kWh per month; total: kWh per year. Series: dc = PV (DC) output, ac = inverter AC
    /// output, supplied = grid import, feedIn = grid export. totals_kwh comes from the energy
    /// counters: production.dc = PV (DC) energy, production.ac = AC output (= self_consumed +
    /// exported), battery_net = charged - discharged (> 0 = stored); summing the 10-min series
    /// can differ from them by a few %, more on cloudy days. Today: the current 10-min slot is
    /// partial and later slots are null; week/month/year only hold days that are over (today
    /// is null). Read `notes` when present.
    #[tool(annotations(
        title = "Energy history",
        read_only_hint = true,
        open_world_hint = true
    ))]
    async fn get_history(&self, Parameters(p): Parameters<HistoryParams>) -> ToolResult {
        let s = self.client.station().await.map_err(err)?;
        let now = LocalNow::get();
        let day = match p.date.as_deref() {
            Some(d) => {
                Date::parse(d).ok_or_else(|| format!("invalid date '{d}', expected YYYY-MM-DD"))?
            }
            None => now.today,
        };
        let first_of = |month: u32| Date {
            year: day.year,
            month,
            day: 1,
        };
        let (path, date, first) = match p.period {
            Period::Daily => ("daily", day.to_string(), day),
            Period::Week => {
                let (mon, sun) = day.week_bounds();
                ("week", format!("{mon},{sun}"), mon)
            }
            Period::Month => (
                "month",
                format!("{:04}-{:02}", day.year, day.month),
                first_of(day.month),
            ),
            Period::Year => ("year", format!("{:04}", day.year), first_of(1)),
            Period::Total => ("total", format!("{day}T00:00:00"), day),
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
        let dc = match p.period {
            Period::Daily => match self.daily_dc_counter(&s.plant_id, day, now.today).await {
                Ok(Some(kwh)) => DcSource::Counter(kwh),
                Ok(None) => DcSource::Missing("no counter for this day".to_owned()),
                Err(e) => DcSource::Missing(e.to_string()),
            },
            _ => DcSource::Series,
        };
        let window = Window {
            period: p.period,
            date: &date,
            first,
            now,
        };
        to_json(&shape_history(
            &raw,
            window,
            p.resolution,
            p.series.as_deref(),
            &dc,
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

    /// Hardware status: inverter (AC power, per-MPPT PV strings, per-phase grid and backup
    /// outputs, battery pack voltage / current / SOH / temperature), its latest internal
    /// temperature, battery modules and battery alarms (empty lists = none active). Module
    /// voltage / current / power are pack-level values, repeated on every module.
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
        let sections: [(&str, &str, Params, Shape); 3] = [
            (
                "inverter",
                "/plant/storage/detail/v2",
                vec![("id", id.clone()), ("isno", isno.clone())],
                shape_inverter,
            ),
            (
                "batteries",
                "/plant/batteryList",
                vec![
                    ("current", "1".into()),
                    ("pageSize", "10".into()),
                    ("stationId", id.clone()),
                ],
                shape_batteries,
            ),
            (
                "alarms",
                "/tbinverterstorage/warnOrErrorDetail",
                vec![("stationId", id), ("isno", isno)],
                shape_alarms,
            ),
        ];
        for (name, path, params, shape) in sections {
            let shaped = self.client.get(path, &params).await.map(|v| match v {
                Value::Null => json!({}),
                v => shape(&v),
            });
            let v = match shaped {
                // Nothing recognised in a successful answer: the payload moved or changed.
                // Say so instead of returning an empty section that reads as "all clear".
                Ok(Value::Object(o)) if o.is_empty() => {
                    json!({ "error": format!("{path}: unexpected or empty payload") })
                }
                Ok(v) => v,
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
    /// The inverter's DC (PV) energy counter for one day, the "DC" production of the web app.
    /// The daily chart does not carry it (its `productionData.dc` is the AC output): read it
    /// from `detail/international` for today, from the month chart for a past day.
    async fn daily_dc_counter(
        &self,
        plant_id: &str,
        day: Date,
        today: Date,
    ) -> Result<Option<f64>, ApiError> {
        if day == today {
            let r = self
                .client
                .get(
                    "/plant/detail/international",
                    &[("id", plant_id.to_owned())],
                )
                .await?;
            let detail = r.get("detail").unwrap_or(&r);
            return Ok(detail.pointer("/dailyProduction/dc").and_then(num));
        }
        if day.to_days() > today.to_days() {
            return Ok(None);
        }
        let month = self
            .client
            .get(
                "/chart/production/international/month",
                &[
                    ("plantId", plant_id.to_owned()),
                    ("isno", String::new()),
                    ("date", format!("{:04}-{:02}", day.year, day.month)),
                ],
            )
            .await?;
        Ok(month
            .pointer("/data/dc")
            .and_then(Value::as_array)
            .and_then(|days| days.get(day.day as usize - 1))
            .and_then(num))
    }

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

/// Where the DC (PV) energy total of a `get_history` answer comes from.
#[derive(Debug, Clone, PartialEq)]
enum DcSource {
    /// The inverter's DC energy counter for the day (`period=daily`).
    Counter(f64),
    /// The counter could not be read: estimate it from the 10-minute samples.
    Missing(String),
    /// Week, month, year and total: the `dc` series is already made of daily counters.
    Series,
}

/// Is a point of a `get_history` series a measurement, the slot in progress, or padding
/// for a slot that has not happened (or not been consolidated) yet?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    Done,
    Partial,
    NotYet,
}

/// Solplanet pads what it has not got yet with `0.0`: the 10-minute slots after now in
/// `daily`, and today and the days after it in `week` / `month` (their values are only
/// consolidated once the day is over). Tell those slots from real zeros.
fn slot(period: Period, first: Date, label: &str, i: usize, now: LocalNow) -> Slot {
    let today = now.today.to_days();
    match period {
        Period::Daily => {
            let day = first.to_days();
            if day < today {
                return Slot::Done;
            }
            if day > today {
                return Slot::NotYet;
            }
            let start = label
                .split_once(':')
                .and_then(|(h, m)| Some(h.parse::<u32>().ok()? * 60 + m.parse::<u32>().ok()?))
                .unwrap_or(i as u32 * 10);
            if start + 10 <= now.minutes {
                Slot::Done
            } else if start <= now.minutes {
                Slot::Partial
            } else {
                Slot::NotYet
            }
        }
        Period::Week | Period::Month => {
            let day = first.to_days() + i as i64;
            if day < today {
                Slot::Done
            } else {
                Slot::NotYet
            }
        }
        Period::Year => {
            let month = i as u32 + 1;
            match (first.year.cmp(&now.today.year), month.cmp(&now.today.month)) {
                (std::cmp::Ordering::Less, _) => Slot::Done,
                (std::cmp::Ordering::Greater, _) => Slot::NotYet,
                (_, std::cmp::Ordering::Less) => Slot::Done,
                (_, std::cmp::Ordering::Equal) => Slot::Partial,
                (_, std::cmp::Ordering::Greater) => Slot::NotYet,
            }
        }
        Period::Total => Slot::Done,
    }
}

/// The period a `get_history` answer covers, and when it is asked.
#[derive(Debug, Clone, Copy)]
struct Window<'a> {
    period: Period,
    /// The `date` sent to the API, echoed in the answer.
    date: &'a str,
    /// The first day the period covers: the day itself for `daily`, the Monday for `week`,
    /// the 1st of the month for `month`, the 1st of January for `year`.
    first: Date,
    now: LocalNow,
}

fn shape_history(
    raw: &Value,
    w: Window,
    resolution: Resolution,
    only: Option<&[String]>,
    dc: &DcSource,
) -> Value {
    let Window {
        period,
        date,
        first,
        now,
    } = w;
    let x: Vec<String> = raw
        .get("x")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let slots: Vec<Slot> = (0..x.len())
        .map(|i| slot(period, first, &x[i], i, now))
        .collect();
    let mut notes: Vec<String> = Vec::new();
    if let Some(i) = slots.iter().position(|s| *s == Slot::Partial) {
        notes.push(match period {
            Period::Daily => format!("the {} slot is in progress: its value is partial", x[i]),
            _ => format!(
                "{} is in progress: it only counts the days before today",
                x[i]
            ),
        });
    }
    if period != Period::Daily && slots.contains(&Slot::NotYet) {
        notes.push(
            "today and later days are null: Solplanet adds a day to week/month/year once it \
             is over (period=daily or get_today_summary has today)"
                .to_owned(),
        );
    }

    // A day's series are power samples, in the unit the answer names: "W" instead of the
    // usual "kW" on some mornings. Everything below counts in kW.
    let daily_scale = match raw.get("unit").and_then(Value::as_str) {
        Some(unit) if period == Period::Daily => to_watts(1.0, Some(unit)) / 1_000.0,
        _ => 1.0,
    };

    // Every series, with the padding turned into nulls.
    let data: Vec<(String, Vec<Option<f64>>)> = raw
        .get("data")
        .and_then(Value::as_object)
        .map(|data| {
            data.iter()
                .map(|(name, values)| {
                    // The state of charge is a percentage, whatever the unit of the rest.
                    let scale = if name == "soc" { 1.0 } else { daily_scale };
                    let vals = series_values(values)
                        .into_iter()
                        .zip(slots.iter().chain(std::iter::repeat(&Slot::Done)))
                        .map(|(v, s)| {
                            if *s == Slot::NotYet {
                                None
                            } else {
                                v.map(|v| v * scale)
                            }
                        })
                        .collect();
                    (name.clone(), vals)
                })
                .collect()
        })
        .unwrap_or_default();

    // DC energy: the counter for a day, the sum of the daily counters otherwise.
    let dc_series = data.iter().find(|(n, _)| n == "dc").map(|(_, v)| v);
    let dc_sum = dc_series.map(|v| v.iter().flatten().sum::<f64>());
    let dc_kwh = match (period, dc) {
        (Period::Daily, DcSource::Counter(c)) if *c > 0.0 || dc_sum.unwrap_or(0.0) < 0.5 => {
            Some(*c)
        }
        (Period::Daily, DcSource::Counter(_)) => {
            notes.push(
                "production.dc estimated from the 10-minute power samples (the counter reads 0)"
                    .to_owned(),
            );
            dc_sum.map(|s| s / 6.0)
        }
        (Period::Daily, DcSource::Missing(why)) => {
            notes.push(format!(
                "production.dc estimated from the 10-minute power samples (counter unavailable: {why})"
            ));
            dc_sum.map(|s| s / 6.0)
        }
        _ => dc_sum,
    };

    let hourly = period == Period::Daily && resolution == Resolution::Hour;
    let mut series = Map::new();
    for (name, vals) in data {
        if only.is_some_and(|o| !o.iter().any(|s| s.eq_ignore_ascii_case(&name))) {
            continue;
        }
        let vals = if hourly {
            to_hourly(&x, &vals, name == "soc")
        } else {
            vals
        };
        let vals: Vec<Value> = vals
            .into_iter()
            .map(|v| v.map_or(Value::Null, |x| json!(round(x, 2))))
            .collect();
        series.insert(name, Value::Array(vals));
    }
    let (x, unit) = if hourly {
        (
            (0..24).map(|h| format!("{h:02}:00")).collect(),
            "kWh per hour (soc: % at end of hour)".to_owned(),
        )
    } else if period == Period::Daily {
        (x, "kW (10-min average power)".to_owned())
    } else {
        let unit = raw.get("unit").and_then(Value::as_str).unwrap_or("kWh");
        (x, unit.to_owned())
    };

    let total = |obj: &str, key: &str| {
        raw.get(obj)
            .and_then(|o| o.get(key))
            .and_then(num)
            .map(|v| round(v, 2))
    };
    let mut out = json!({
        "period": period_name(period),
        "date": date,
        "unit": unit,
        "totals_kwh": compact(json!({
            "production": {
                // Solplanet names it `dc`, but it is the AC output: self_consumed + exported.
                "ac": total("productionData", "dc"),
                "dc": dc_kwh.map(|v| round(v, 2)),
                "self_consumed": total("productionData", "selfConsumption"),
                "exported": total("productionData", "gridFeedIn"),
                "battery_net": total("productionData", "battery"),
            },
            "consumption": {
                "total": total("consumptionData", "consumption"),
                "from_production": total("consumptionData", "selfConsumption"),
                "imported": total("consumptionData", "gridSupplied"),
            },
        }), &[]),
        "x": x,
        "series": series,
    });
    if !notes.is_empty() {
        out["notes"] = json!(notes);
    }
    out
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

/// Fold 10-minute kW points into 24 hourly kWh values: the point "09:00" covers
/// 09:00–09:10, so the hour "09:00" is 09:00–10:00, worth the sum of its points / 6.
/// An hour with no point is null; the hour in progress only counts what is measured so far.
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
            (false, false) => Some(b.iter().sum::<f64>() / 6.0),
        })
        .collect()
}

/// `{p, v, i}` rows of `storage/detail/v2` (one per MPPT or per phase), labelled by `label`.
fn shape_rows(list: Option<&Value>, label: (&str, &str), power_key: &str) -> Value {
    let rows = list.and_then(Value::as_array).into_iter().flatten();
    rows.map(|r| {
        let mut m = Map::new();
        m.insert(label.1.into(), r.get(label.0).cloned().unwrap_or_default());
        m.insert("voltage_v".into(), json!(r.get("v").and_then(num)));
        m.insert("current_a".into(), json!(r.get("i").and_then(num)));
        m.insert(power_key.into(), json!(r.get("p").and_then(num)));
        compact(Value::Object(m), NOISE)
    })
    .collect()
}

/// Hybrid inverter detail (`storage/detail/v2`). Energy counters (`etd`, `eto`) and the
/// timestamps are left out: their scaling / time zone are unreliable (see the API notes).
fn shape_inverter(d: &Value) -> Value {
    let n = |k: &str| d.get(k).and_then(num);
    compact(
        json!({
            "ac_w": n("pac"),
            "pv_strings": shape_rows(d.get("pvList"), ("mppt", "mppt"), "power_w"),
            // On the AC side `p` is exactly v × i, i.e. apparent power.
            "ac_phases": shape_rows(d.get("acList"), ("unit", "phase"), "power_va"),
            "backup_phases": shape_rows(d.get("epsList"), ("unit", "phase"), "power_va"),
            "battery": {
                "soc_pct": n("soc"),
                "soh_pct": n("soh"),
                "voltage_v": n("battery_voltage"),
                "current_a": n("battery_current"),
                "power_w": n("battery_power"),
                "temp_c": n("battery_temp"),
            },
        }),
        NOISE,
    )
}

/// Battery modules of `plant/batteryList` (`records[].batteryList[]`), without the paging
/// envelope, internal ids and serials.
fn shape_batteries(v: &Value) -> Value {
    let records = v.get("records").and_then(Value::as_array);
    records
        .into_iter()
        .flatten()
        .filter_map(|r| r.get("batteryList").and_then(Value::as_array))
        .flatten()
        .map(|b| {
            let n = |k: &str| b.get(k).and_then(num);
            compact(
                json!({
                    "index": n("batteryHost"),
                    "model": b.get("context"),
                    "manufacturer": b.get("manufactoty"),
                    "part_no": b.get("partno"),
                    "soc_pct": n("bat_soc"),
                    "soh_pct": n("bat_soh"),
                    "voltage_v": n("voltage"),
                    "current_a": n("current"),
                    "power_w": n("bat_pac"),
                    "temp_c": n("temp"),
                    "firmware": b.get("softwarever"),
                    "hardware": b.get("hardwarever"),
                    // "2026.11.30 08:12" → "2026-11-30 08:12"
                    "updated_at": b.get("insdt").and_then(Value::as_str).map(|t| t.replace('.', "-")),
                }),
                NOISE,
            )
        })
        .collect()
}

/// Alarm lists of `warnOrErrorDetail`. Empty lists are kept: they are the "no alarm" answer.
fn shape_alarms(m: &Value) -> Value {
    let lists = m.as_object().into_iter().flatten();
    Value::Object(
        lists
            .map(|(k, v)| {
                let key = match k.as_str() {
                    "battery_error_state" => "battery_errors",
                    "battery_warn_state" => "battery_warnings",
                    other => other,
                };
                (key.to_owned(), compact(v.clone(), NOISE))
            })
            .collect(),
    )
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
            "pv": 420.0, "pv_u": "W", "load": 2.85, "load_u": "kW",
            "battery": 2.405, "battery_u": "kW", "grid": 25.0, "grid_u": "W",
            "soc": "35", "lastUpdateTime": "2026-06-05 08:30:00"
        });
        let r = shape_realtime(&f);
        assert_eq!(r["load_w"], 2850.0);
        assert_eq!(r["battery_w"], 2405.0);
        assert_eq!(r["battery_state"], "discharging");
        assert_eq!(r["grid_state"], "importing");
        assert_eq!(r["soc_pct"], 35.0);
    }

    #[test]
    fn device_status_is_shaped() {
        // Payload shapes as seen on 2026-11-30, trimmed, with made-up values.
        let detail = json!({
            "battery_state": 3, "battery_power": 1520, "eto": 12.34, "battery_voltage": 305,
            "pvList": [{"p": 46, "mppt": "MPPT1", "v": 241.7, "i": 0.19},
                       {"p": 0, "mppt": "MPPT4", "v": 0, "i": 0}],
            "soc": 52, "timeStr": "05.06.2026,03:20", "ludt": 1_780_000_000_000_i64,
            "epsList": [{"p": 0, "unit": "U", "v": 229.8, "i": 0}],
            "soh": 98, "battery_current": 5.0, "pac": 1480, "etd": 310,
            "batteryDetail": {"charge_max": 100, "mod_r": 2},
            "acList": [{"p": 690, "unit": "U", "v": 230.0, "i": 3.0}],
            "battery_temp": 18.5
        });
        let inv = shape_inverter(&detail);
        assert_eq!(inv["ac_w"], 1480.0);
        assert_eq!(
            inv["pv_strings"][0],
            json!({"mppt": "MPPT1", "voltage_v": 241.7, "current_a": 0.19, "power_w": 46.0})
        );
        assert_eq!(
            inv["pv_strings"][1]["power_w"], 0.0,
            "idle strings are kept"
        );
        assert_eq!(inv["ac_phases"][0]["phase"], "U");
        assert_eq!(inv["ac_phases"][0]["power_va"], 690.0);
        assert_eq!(inv["backup_phases"][0]["voltage_v"], 229.8);
        assert_eq!(
            inv["battery"],
            json!({"soc_pct": 52.0, "soh_pct": 98.0, "voltage_v": 305.0,
                   "current_a": 5.0, "power_w": 1520.0, "temp_c": 18.5})
        );
        for dropped in ["eto", "etd", "timeStr", "ludt", "batteryDetail"] {
            assert!(inv.get(dropped).is_none());
        }
        assert_eq!(shape_inverter(&json!({"unexpected": 1})), json!({}));

        let list = json!({
            "currentPageNum": 1, "pageSize": 10, "totalSize": 0,
            "records": [{"psno": "DONGLE", "batteryList": [{
                "bat_pac": "1520.00", "bat_soc": 52, "bat_soh": 98, "batteryHost": 1,
                "context": "Ai-HB G2 series", "current": 5.0, "hardwarever": "V2.0",
                "id": "module-1", "insdt": "2026.06.05 10:20", "isno": "INVERTER",
                "manufactoty": "AISWEI", "partno": "PN-0000001", "psno": "DONGLE",
                "softwarever": "V1.2.3", "temp": 18.5, "voltage": 305.0
            }]}]
        });
        let bats = shape_batteries(&list);
        assert_eq!(
            bats,
            json!([{"index": 1.0, "model": "Ai-HB G2 series", "manufacturer": "AISWEI",
                    "part_no": "PN-0000001", "soc_pct": 52.0, "soh_pct": 98.0,
                    "voltage_v": 305.0, "current_a": 5.0, "power_w": 1520.0, "temp_c": 18.5,
                    "firmware": "V1.2.3", "hardware": "V2.0",
                    "updated_at": "2026-06-05 10:20"}])
        );
        assert_eq!(shape_batteries(&json!({"records": []})), json!([]));

        let none = shape_alarms(&json!({"battery_error_state": [], "battery_warn_state": []}));
        assert_eq!(none, json!({"battery_errors": [], "battery_warnings": []}));
        assert_eq!(shape_alarms(&Value::Null), json!({}));
    }

    fn d(s: &str) -> Date {
        Date::parse(s).unwrap()
    }

    fn at(today: &str, hh: u32, mm: u32) -> LocalNow {
        LocalNow {
            today: d(today),
            minutes: hh * 60 + mm,
        }
    }

    fn window<'a>(period: Period, date: &'a str, first: &str, now: LocalNow) -> Window<'a> {
        Window {
            period,
            date,
            first: d(first),
            now,
        }
    }

    /// A made-up day: 144 ten-minute points, `f(i)` for point i, as the API sends them (strings).
    fn day_points(f: impl Fn(usize) -> f64) -> Vec<Value> {
        (0..144).map(|i| json!(f(i).to_string())).collect()
    }

    fn day_x() -> Vec<String> {
        (0..144)
            .map(|i| format!("{:02}:{:02}", i / 6, (i % 6) * 10))
            .collect()
    }

    /// Invented totals, consistent like the real ones: ac = self-consumed + exported.
    fn totals() -> (Value, Value) {
        (
            json!({"dc": 40.0, "selfConsumption": 30.0, "gridFeedIn": 10.0, "battery": 2.5}),
            json!({"consumption": 50.0, "selfConsumption": 30.0, "gridSupplied": 20.0}),
        )
    }

    #[test]
    fn daily_history_folds_to_hours_and_names_the_totals() {
        let (production, consumption) = totals();
        let raw = json!({
            "x": day_x(), "unit": "kW",
            "productionData": production, "consumptionData": consumption,
            "data": {
                "consumption": day_points(|i| if i < 6 { 2.0 } else { 1.0 }),
                "soc": day_points(|i| i as f64),
                "dc": day_points(|i| if (60..66).contains(&i) { 6.0 } else { 0.0 }),
                "ac": vec![json!(""); 144],
            }
        });
        let now = at("2026-06-20", 12, 0);
        let w = window(Period::Daily, "2026-06-10", "2026-06-10", now);
        let h = shape_history(&raw, w, Resolution::Hour, None, &DcSource::Counter(6.3));
        assert_eq!(h["x"].as_array().unwrap().len(), 24);
        // Hour "00:00" = 00:00–01:00: six points at 2 kW = 2 kWh.
        assert_eq!(h["series"]["consumption"][0], 2.0);
        assert_eq!(h["series"]["consumption"][1], 1.0);
        assert_eq!(h["series"]["dc"][10], 6.0);
        assert_eq!(h["series"]["soc"][0], 5.0);
        assert_eq!(h["series"]["ac"][0], Value::Null);
        assert_eq!(
            h["totals_kwh"],
            json!({
                "production": {"ac": 40.0, "dc": 6.3, "self_consumed": 30.0, "exported": 10.0, "battery_net": 2.5},
                "consumption": {"total": 50.0, "from_production": 30.0, "imported": 20.0},
            })
        );
        assert!(h.get("notes").is_none());

        let only = vec!["soc".to_owned()];
        let f = shape_history(
            &raw,
            w,
            Resolution::Raw,
            Some(&only),
            &DcSource::Counter(6.3),
        );
        assert_eq!(f["series"].as_object().unwrap().len(), 1);
        assert_eq!(f["series"]["soc"].as_array().unwrap().len(), 144);
        assert_eq!(
            f["totals_kwh"]["production"]["dc"], 6.3,
            "totals ignore the filter"
        );
    }

    #[test]
    fn a_day_in_watts_reads_like_a_day_in_kilowatts() {
        let day = |unit: &str, scale: f64| {
            let (production, consumption) = totals();
            json!({
                "x": day_x(), "unit": unit,
                "productionData": production, "consumptionData": consumption,
                "data": {
                    "consumption": day_points(|i| if i < 6 { 2.0 * scale } else { scale }),
                    "dc": day_points(|i| if (60..66).contains(&i) { 6.0 * scale } else { 0.0 }),
                    "soc": day_points(|_| 40.0),
                }
            })
        };
        let now = at("2026-06-20", 12, 0);
        let w = window(Period::Daily, "2026-06-10", "2026-06-10", now);
        // Without the counter, the DC total comes from the samples: it must follow too.
        let dc = DcSource::Missing("timeout".to_owned());
        for resolution in [Resolution::Hour, Resolution::Raw] {
            let kw = shape_history(&day("kW", 1.0), w, resolution, None, &dc);
            let watts = shape_history(&day("W", 1_000.0), w, resolution, None, &dc);
            assert_eq!(watts, kw);
            assert_eq!(watts["series"]["consumption"][0], 2.0);
            assert_eq!(watts["series"]["soc"][0], 40.0);
            assert_eq!(watts["totals_kwh"]["production"]["dc"], 6.0);
            assert_eq!(watts["totals_kwh"]["consumption"]["total"], 50.0);
        }
    }

    #[test]
    fn today_keeps_the_slot_in_progress_and_nulls_the_padding() {
        let raw = json!({
            "x": day_x(),
            "data": {
                "consumption": day_points(|i| if i <= 123 { 3.0 } else { 0.0 }),
                "soc": day_points(|i| if i <= 123 { 40.0 } else { 0.0 }),
            }
        });
        // 20:33: the "20:30" slot (index 123) is in progress, "20:40" onwards is padding.
        let now = at("2026-06-10", 20, 33);
        let w = window(Period::Daily, "2026-06-10", "2026-06-10", now);
        let dc = DcSource::Counter(0.0);
        let r = shape_history(&raw, w, Resolution::Raw, None, &dc);
        assert_eq!(r["series"]["consumption"][123], 3.0);
        assert_eq!(r["series"]["consumption"][124], Value::Null);
        assert_eq!(r["series"]["soc"][143], Value::Null);
        assert_eq!(
            r["notes"][0],
            "the 20:30 slot is in progress: its value is partial"
        );

        let h = shape_history(&raw, w, Resolution::Hour, None, &dc);
        // Hour 20: four points measured (20:00..20:30) = 2 kWh so far, not 3 kWh nor 1.5.
        assert_eq!(h["series"]["consumption"][20], 2.0);
        assert_eq!(h["series"]["consumption"][21], Value::Null);
        assert_eq!(h["series"]["soc"][20], 40.0);
        assert_eq!(h["series"]["soc"][23], Value::Null);
    }

    #[test]
    fn a_missing_or_empty_dc_counter_falls_back_on_the_samples() {
        let raw = json!({
            "x": day_x(),
            "data": {"dc": day_points(|i| if (60..72).contains(&i) { 3.0 } else { 0.0 })},
        });
        let now = at("2026-06-20", 12, 0);
        let w = window(Period::Daily, "2026-06-10", "2026-06-10", now);
        let missing = DcSource::Missing("timeout".to_owned());
        let r = shape_history(&raw, w, Resolution::Hour, None, &missing);
        assert_eq!(r["totals_kwh"]["production"]["dc"], 6.0);
        assert!(
            r["notes"][0]
                .as_str()
                .unwrap()
                .contains("counter unavailable: timeout")
        );
        let zero = shape_history(&raw, w, Resolution::Hour, None, &DcSource::Counter(0.0));
        assert_eq!(zero["totals_kwh"]["production"]["dc"], 6.0);
        assert!(
            zero["notes"][0]
                .as_str()
                .unwrap()
                .contains("counter reads 0")
        );
        // A dark day: a zero counter is a real zero.
        let dark = json!({"x": day_x(), "data": {"dc": day_points(|_| 0.0)}});
        let r = shape_history(&dark, w, Resolution::Hour, None, &DcSource::Counter(0.0));
        assert_eq!(r["totals_kwh"]["production"]["dc"], 0.0);
        assert!(r.get("notes").is_none());
    }

    #[test]
    fn month_nulls_today_and_later_and_sums_the_dc_counters() {
        let (production, consumption) = totals();
        let days = |vals: &[f64]| {
            (0..30)
                .map(|i| json!(vals.get(i).copied().unwrap_or(0.0).to_string()))
                .collect::<Vec<_>>()
        };
        let raw = json!({
            "x": (1..=30).map(|n| format!("{n:02}")).collect::<Vec<_>>(),
            "productionData": production, "consumptionData": consumption,
            "data": {"dc": days(&[12.5, 20.0, 7.5]), "ac": days(&[10.0, 18.0, 6.0])},
        });
        // Asked on the 3rd: the 1st and 2nd are over, the 3rd is still padded with 0.
        let now = at("2026-06-03", 20, 0);
        let w = window(Period::Month, "2026-06", "2026-06-01", now);
        let r = shape_history(&raw, w, Resolution::Hour, None, &DcSource::Series);
        assert_eq!(r["series"]["dc"][1], 20.0);
        assert_eq!(r["series"]["dc"][2], Value::Null);
        assert_eq!(r["series"]["ac"][29], Value::Null);
        assert_eq!(r["totals_kwh"]["production"]["dc"], 32.5);
        assert_eq!(r["totals_kwh"]["production"]["ac"], 40.0);
        assert!(
            r["notes"][0]
                .as_str()
                .unwrap()
                .starts_with("today and later days are null")
        );

        // A past month is left alone, zeros included.
        let past = window(
            Period::Month,
            "2026-06",
            "2026-06-01",
            at("2026-08-01", 9, 0),
        );
        let r = shape_history(&raw, past, Resolution::Hour, None, &DcSource::Series);
        assert_eq!(r["series"]["dc"][29], 0.0);
        assert!(r.get("notes").is_none());
    }

    #[test]
    fn slots_of_a_week_and_a_year() {
        let now = at("2026-06-10", 9, 0); // a Wednesday
        let mon = d("2026-06-08");
        let week: Vec<Slot> = (0..7)
            .map(|i| slot(Period::Week, mon, "", i, now))
            .collect();
        assert_eq!(week[1], Slot::Done);
        assert_eq!(week[2], Slot::NotYet);
        let jan = d("2026-01-01");
        assert_eq!(slot(Period::Year, jan, "5", 4, now), Slot::Done);
        assert_eq!(slot(Period::Year, jan, "6", 5, now), Slot::Partial);
        assert_eq!(slot(Period::Year, jan, "7", 6, now), Slot::NotYet);
        assert_eq!(
            slot(Period::Year, d("2025-01-01"), "12", 11, now),
            Slot::Done
        );
        assert_eq!(slot(Period::Total, jan, "2026", 0, now), Slot::Done);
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
