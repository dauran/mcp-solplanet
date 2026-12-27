# Solplanet Cloud API (reverse-engineered)

These notes were reconstructed from the `cloud.solplanet.net` front-end (network calls and JS bundles). There is no official documentation behind it: this is the website's internal API and it can change without notice.

✅ = called and checked on a real installation (ASW020K-TH hybrid inverter, 2 × Ai-HB G2 batteries). 🔍 = seen in the front-end code, not exercised.

## Basics

- **Base URL**: `https://cloud.solplanet.net/api`
- **Auth**: both a `token: <32 hex>` header (not `Authorization`) **and** an `apitoken=<JWT>` cookie, both returned by login. ✅ Token without the cookie → HTTP 444 `code: "I400JR"`. No token → HTTP 444 `code: "I400MP"`. Treat any 444 / `I400*` as "log in again".
- **HTTP 200 means nothing**: always check `body.code === 200`.
- **The payload key depends on the endpoint** ✅: `result` for most of them, `data` for login, `deviceList.data` for `storage/detail/v2`, `map` for `warnOrErrorDetail`. An endpoint read with the wrong key looks like an empty success.
- `msg` is in Chinese (`请求成功` = success). Ignore it.
- Headers: `token`, `locale: en_US` (only changes the `msg` language), `Accept: application/json`.

### Login ✅ (front-end code read)

```
POST /api/user/login?account=<email>&password=<password>
```

Parameters go in the **query string**, and the password is sent in plain text (over HTTPS, no client-side hashing). Response: `data.token` (→ `token` header), `data.apitoken` (a ~570-char JWT, → `apitoken` cookie; the front sets it with a 7-day expiry), `data.ipaddr`, `data.mobileEmail`. Lifetimes are unknown, so re-login on 444 / `I400*`.

- Wrong account or password: HTTP 200, `code: 20001`, `msg: "用户名或密码错误"` ✅ (2026-12-12).
- **The sign-in is fragile** ✅ (2026-12-11/12): for a whole day it answered HTTP 504 from the Aliyun API gateway (`X-Ca-Error-Code: D504TO`, "Backend service request timeout"), then HTTP 200 `code: 500`, `msg: "运行时异常"` (runtime exception) for a real account, while a made-up account still got `20001` in 0.5 s and every other endpoint, and the official app with its existing session, kept working. The web front (`p__User__login__index` chunk, 2026-12-12) still posts to `/api/user/login` with `account` and `password` in the query string: the endpoint has not moved. Hence: keep the session and reuse it across runs, sign in only when it is rejected.

## Station

### ✅ `GET /plant/plantDetailFlow?plantId={id}`: realtime flows

```json
{
  "pv": 420.0,   "pv_u": "W",
  "load": 2.835, "load_u": "kW",
  "battery": 2.405, "battery_u": "kW",
  "grid": 10.0,  "grid_u": "W",
  "soc": "35",   "soc_u": "%",
  "storageFlag": true, "meterFlag": true,
  "lastUpdateTime": "2026-06-05 08:30:00"
}
```

- **Units vary** (W or kW depending on the value), so always normalise with the `*_u` fields.
- `soc` is a string.
- Sign convention: `load = pv + battery + grid`. So `battery > 0` = discharging, `grid > 0` = importing.

### ✅ `GET /plant/detail/international?id={id}`

`result.{permissions, weather, detail}`. Useful `detail` fields: `ePower` (W), `eToday` / `eTotal` (kWh), `dailyProduction` `{ac, dc, consumption}` (✅ 2026-12-10: today's AC output and **DC (PV) counter**, e.g. `ac: 5.2, dc: 6.4`; the only place where today's DC energy shows), `dailyConsumption` `{consumed, feedIn, supplied}`, `dayRate` / `monthRate` / `yearRate` / `totalRate` `{selfConsumption, selfSufficiency}`, `buyxs` / `gainxs` (buy/sell price), `savings`, `totalpower`, `timezone`. It also returns a `portkey` internal key, which should never be logged.

### Others

✅ `GET /plant/plantList?own=1&type=1&name=&state=0` (front-end query) → `result` is an **array** of `{stationid, stationname, city, power, powerUnit, etoday, etodayUnit, etotal, etotalUnit, totalpower, status, ludt, …}`.

✅ `/plant/getHighFlushFlag?stationid={id}`. 🔍 `/plant/info`, `/plant/dashboard`, `/plant/errlist/`, `/plant/setHighFlush`, `/plant/peakValleyPriceQuery` (+ `Save` / `Update`: peak/off-peak tariffs).

## History

✅ `GET /chart/production/international/{period}?plantId={id}&isno=&date={date}`

| `period` | `date` | points | unit |
|---|---|---|---|
| `daily` | `2026-11-28` | 144 (10 min, `x` = `"00:00"` … `"23:50"`) | kW **or W**, see below |
| `week` | `2026-11-23,2026-11-29` (Mon,Sun) | 7 | kWh |
| `month` | `2026-11` | 28–31 | kWh |
| `year` | `2026` | 12 | kWh |
| `total` | ISO datetime | 1 per year | kWh |

An empty `isno` means the whole station.

**The unit of a daily answer varies** ✅ (2026-12-27): `unit` is usually `"kW"`, but it was `"W"` for the current day, read early in the morning before any real production. It applies to every series of `data` except `soc`; `productionData` and `consumptionData` stay in kWh. Always convert with `unit`. What makes it switch is not known: no production yet is the likely reason 🔍.

```json
{
  "x": ["00:00", "00:10"],
  "unit": "kW",
  "productionData":  {"dc": 42.6, "selfConsumption": 30.1, "battery": 8.2, "gridFeedIn": 12.5},
  "consumptionData": {"consumption": 38.4, "selfConsumption": 30.1, "gridSupplied": 8.3},
  "data": {
    "ac": [], "dc": [], "consumption": [], "supplied": [], "feedIn": [],
    "acFeedIn": [], "selfConsumption": [],
    "batteryCharge": [], "batteryDischarge": [], "soc": []
  }
}
```

`batteryCharge`, `batteryDischarge`, `soc`, `selfConsumption` and `acFeedIn` only exist for `daily`. Values are **strings** for daily/week/month and **numbers** for year/total. Series: `dc` = PV (DC) output, `ac` = inverter AC output, `supplied` = imported from the grid, `feedIn` = exported.

### Totals: `productionData.dc` is AC ✅ (2026-12-10)

| Key | What it is |
|---|---|
| `productionData.dc` | **The inverter's AC output, despite its name**: it equals `selfConsumption + gridFeedIn` (42.6 = 30.1 + 12.5 in the example above) and the day's value in the `ac` series of the month chart, not in its `dc` series. Same on week, month and year. |
| `productionData.selfConsumption` / `gridFeedIn` | AC output used in the house / exported |
| `productionData.battery` | Net energy stored, charged − discharged (> 0 = stored, < 0 on a day the battery ends emptier) |
| `consumptionData.consumption` / `selfConsumption` / `gridSupplied` | House consumption, its part covered by the production, its part imported |

There is **no DC (PV) total** in the answer. Per day it is the `dc` series of the **month** chart (the web app's "Energy production (DC)"), and for today `detail/international` → `dailyProduction.dc`. The battery is DC-coupled: its charge never reaches the AC side and its discharge adds to it, so AC can exceed DC on a day the battery empties.

### Time slots ✅ (2026-12-10)

- **A daily point is labelled by the start of its slot**: `"20:30"` is the mean of the 5-minute samples received from 20:30 to 20:40. Observed live: three minutes into a slot its point held the one sample received so far, nine minutes in it held the mean of the two. An hour `"09:00"` built from these points covers 09:00–10:00.
- **Padding is `0.0`, not empty**: for today, the slots after now come back as `"0.0"` (SOC included), and the slot in progress is partial and still moving.
- **week / month / year only hold days that are over**: today, and the days after it, are `0.0` until the day ends, and the period's `productionData` / `consumptionData` leave today out too (`detail/international.eTotal` has it). When exactly a day is added after midnight has not been timed yet 🔍.

### Counters vs samples

`productionData`, `consumptionData` and the week/month/year values come from energy counters (0.1 kWh steps for production). The daily series are averages of power samples, so their sum / 6 drifts from the counters by a few %, more on cloudy days: about −5 % for PV on an overcast day, −0.1 % on a clear one, and a few % either way for the grid import. Use the counters for energy, the series for shapes.

## Devices

| Endpoint | Returns |
|---|---|
| ✅ `GET /plant/invList?current=1&pageSize=10&plantId={id}` | inverters (`isno` = serial) |
| ✅ `GET /plant/batteryList?current=1&pageSize=10&stationId={id}` | battery modules, in `result.records[].batteryList[]` (see below) |
| ✅ `GET /inverter/findOneByisno?isno={isno}` | `stationid`, `psno` (= the WiFi/LAN dongle serial, 12 chars), `maxPower`, `isStorage`, `softver`… |
| ✅ `GET /plant/storage/detail/v2?id={id}&isno={isno}` | hybrid inverter detail, in **`deviceList.data`** (see below) |
| ✅ `GET /plant/battery/detail?isno={isno}&stationId={id}` | battery settings (see below) |
| ✅ `GET /tbinverterstorage/warnOrErrorDetail?stationId={id}&isno={isno}` | battery alarms, in **`map`**: `{"battery_error_state": [], "battery_warn_state": []}` (empty = none; the shape of an entry has not been seen yet 🔍) |

### `storage/detail/v2` ✅ (2026-11-30, 2026-12-10)

```json
{"code": 200, "msg": "Success", "deviceList": {"data": {
  "pac": 1480,
  "pvList":  [{"mppt": "MPPT1", "v": 241.7, "i": 0.19, "p": 46}, {"mppt": "MPPT4", "v": 0, "i": 0, "p": 0}],
  "acList":  [{"unit": "U", "v": 230.0, "i": 3.0, "p": 690}],
  "epsList": [{"unit": "U", "v": 229.8, "i": 0, "p": 0}],
  "soc": 52, "soh": 98, "battery_voltage": 305, "battery_current": 5.0,
  "battery_power": 1520, "battery_temp": 18.5, "battery_state": 3, "battery_comm_state": 10,
  "etd": 310, "etdUnit": "kWh", "eto": 12.34, "etoUnit": "MWh", "hto": "180", "htoUnit": "h",
  "timeStr": "05.06.2026,03:20", "ludt": 1780000000000,
  "batteryDetail": {"mod_r": 2, "type": 1, "muf": 5, "mod": 9, "num": 6, "charge_max": 100, "discharge_max": 10}
}}}
```

- `isno` is mandatory: without it the answer is `code: 500`, `msg: 空指针` (null pointer).
- `pvList` = one row per MPPT (W), `acList` = grid-side phases U/V/W, `epsList` = backup (EPS) output. On the AC rows `p` is exactly `v × i`, so it is apparent power (VA), not the real power: the three phases can add up to well above `pac`.
- **`timeStr` / `ludt` are shifted, not stale**: they read 7 h behind the plant's local time, yet every value matched a `batteryList` read at the same minute. The 7 h gap is UTC+8 minus the plant's UTC+1. Do not use them as the data's age.
- **Energy counters are mis-scaled**: `etd` is labelled kWh but holds the day's kWh × 100, `eto` is labelled MWh but holds the total in tens of kWh (× 10 gives kWh). Seen on two different days against `detail/international`. Use `detail/international` for energy.
- `battery_state`: `1` idle, `3` discharging. The charging value, and the sign of `battery_power` while charging, are not known yet 🔍.
- `pac` goes negative at night: the inverter's own draw, a few tens of W, while the AC rows still show current on every phase.

### `batteryList` ✅

`result.records[]` = one entry per dongle (`psno`), each with a `batteryList[]` of modules: `batteryHost` (1-based index), `context` (model), `manufactoty` (sic), `partno`, `bat_soc`, `bat_soh`, `voltage`, `current`, `bat_pac` (a string, W), `temp`, `softwarever`, `hardwarever`, `insdt` (last data, `yyyy.MM.dd HH:mm`, plant local time), `createdt` (commissioning), `capacity` (unit unknown 🔍). `voltage` / `current` / `bat_pac` / `bat_soc` are pack-level values repeated on every module. `isno` here is the inverter's serial, not the module's.

Read under `result`, `storage/detail/v2` looks like a `null` success: its payload is in `deviceList.data`. `/equip/invdetail/v2?isno={isno}` was also read as `null` on 2026-12-10, probably for the same reason (its payload key is not known yet 🔍). A wrong parameter name (`plantId` in place of `id`) is turned away with an authentication error, not a 400.

### Inverter curves

✅ `GET /chart/hyperbola?isno={isno}&id={id}&date={ms}` (2026-12-10): the curves of the inverter's detail page for the day of `date` (a Unix timestamp in milliseconds), one point about every 5 minutes. Keys: `vpv`, `ipv`, `pdc`, `vac`, `iac`, `pac`, `fac`, `soc`, `str` and `temperature`, the inverter's internal temperature. It is the only place where that temperature shows.

```json
{"temperature": {"unit": "°C", "x": ["00:05", "00:10"], "y": [[24.0, 24.1]]}}
```

## Remote control (`tbremotecmd`)

```
GET  /api/tbremotecmd/remoteRead/{action}?id=…&isno=…&psno=…&cmd=<int>
POST /api/tbremotecmd/remote/{action}?id=…&isno=…&psno=…&cmd=<url-encoded JSON>
```

`id` = station id. Writes put **everything in the query string** (`cmd` = stringified JSON), with no body. Commands are relayed to the dongle: if the inverter is unreachable you get `code: 10012` (`设备不在线`, "device offline") with an HTTP 200.

### Battery work mode: `setbattery`

Read: ✅ `GET /plant/battery/detail` → `{"mod_r": 2, "type": 1, "muf": 5, "mod": 9, "num": 6, "charge_max": 100, "discharge_max": 10}`

Write: 🔍 `POST remote/setbattery`, `cmd = {mod_r, type, muf, mod, num, charge_max, discharge_max}`.

| Mode | `mod_r` | `type` | Behaviour |
|---|---|---|---|
| Self-consumption | 2 | 1 | Load > battery > grid |
| Backup | 3 | 1 | Battery > load > grid |
| Custom | 4 | 1 | weekly slots (`setdefine`) |
| Time of use | 5 | 1 | per-day plan (`setchargeplan`) |
| Simple | 6 | 1 | `setsimplemode` |
| Off-grid | 1 | 2 | Load > battery |

`charge_max` ∈ [50, 100] %, `discharge_max` ∈ [10, 45] % (minimum SOC / outage reserve). `setbattery` sends the whole config (brand `muf`, model `mod`, module count `num`): always re-read `battery/detail` and send those values back unchanged.

### Custom mode: `getdefine` / `setdefine`

✅ `remoteRead/getdefine?cmd=0` → `{"Pin": 3000, "Pout": 3000, "Mon": [184595458, 285258755, 0, 0, 0, 0], "Tus": […], "Wen": […], …, "Sun": […]}` (yes, `Tus` and `Wen`).

- `Pin` / `Pout`: charge / discharge power (W).
- 6 slots per day, `0` = empty. Each slot is an integer whose 8-digit hex is `HH mm DD TT`: start hour, start minute, duration in **minutes** (≤ 255), `02` = charge / `03` = discharge. E.g. `184595458` = `0x0b00b402` → 11:00, 180 min, charge.
- Max 3 charge + 3 discharge per day, no overlap.

🔍 `POST remote/setdefine`, `cmd = {Pin, Pout, Mon:[…], …, Sun:[…]}`.

### Time of use: `getchargeplan` / `setchargeplan`

✅ `remoteRead/getchargeplan?cmd={1..7}` (1 = Monday) → `{"mode": 0, "date": 1, "plan": []}`

🔍 `POST remote/setchargeplan`, base params + `plantId={id}`:

```json
{
  "date": 1,
  "mode": 1,
  "plan": [
    {"s": "00:00", "e": "06:00", "g": 1, "p": 5000, "o": 80},
    {"s": "06:00", "e": "24:00", "g": 0, "p": 5000, "o": 10}
  ]
}
```

- `mode`: `1` = battery priority, `2` = load priority.
- `s` / `e`: `HH:mm`, 5-minute steps, slots **contiguous** from `00:00` to `24:00`, 6 max.
- `g`: allow grid charging on this slot (0/1).
- `p`: power (W), ≤ `maxPower`.
- `o`: target SOC (%), within `[discharge_max, charge_max]`.
- The exact semantics of `p` / `o` depending on `mode` still need validating on a test slot.

🔍 `POST remote/copychargeplan`, `cmd = {original_plan: 1, target_plan: [2,3,4,5]}`. ✅ `remoteRead/getchargestatus?cmd=1` → `{m1, t2, w3, t4, f5, s6, s7}`, presumably a "plan defined" flag per day.

Then switch to TOU with `setbattery` (`mod_r: 5, type: 1`).

### Simple mode 🔍

`getsimplemode` / `setsimplemode`, `cmd = {startTime, endTime, mode, power?}`. Answers `10012` on the reference inverter: probably unsupported by its firmware.

## Local dongle API

Solplanet dongles also expose an HTTP API on the LAN (`http://<dongle-ip>:8484/getdev.cgi?device=2`, `invinfo.cgi`…). The Home Assistant integration `calvinbui/home-assistant-solplanet` and evcc both use it. No cloud, no token, low latency: worth using for realtime data.

## Endpoint inventory (from the JS bundles, mostly untested)

- **plant**: `plantList`, `info`, `create`, `update`, `delete`, `detail/international`, `plantDetailFlow`, `dashboard`, `invList`, `batteryList`, `battery/detail`, `storage/detail/v2`, `envsensorList`, `chargeList`, `errlist/`, `getHighFlushFlag`, `setHighFlush`, `peakValleyPriceQuery/Save/Update`, `reCalcInverter`, `share`, `cancelShare`, `plantShareUser`, `addPmu`, `deletePmu`, `uploadImage`
- **chart**: `production/international/{daily,week,month,year,total}`, `inverter/production/international/v3/`, `inverter/production/international/totalEnergy`, `hyperbola`, `envsensor/hyperbola`, `user/production/`, `user/comparison/`
- **inverter**: `findOneByisno`, `updateByname`, `download`
- **tbremotecmd**: `remote/{action}`, `remoteRead/{action}`, `timeDetail`, `fdbg`, `remote/setscan`
- **charger (EV)**: `ChargeDetailBySn`, `getChargerOperateInfo`, `pileOrdersChart`, `pileUsers`, `getFirmwares`, `getMeterTypes`
- **report / batchJob**: `report/reportList`, `report/save`, `report/testEmail`, `batchJob/report/{page,save,delete}`
- **user / login**: `user/login`, `login/account`, `login/outLogin`, `currentUser`, `user/userprofile`, `user/changepwd`…
- **misc**: `optimizer/getOptimizerList`, `dict/dictList`, `notices`, `service/fault/getCsWarrantyInfoes`
