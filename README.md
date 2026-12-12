# mcp-solplanet

A small, local [MCP](https://modelcontextprotocol.io) server for **Solplanet** solar installations (hybrid inverter + battery), built on the Solplanet Cloud web API (`cloud.solplanet.net`).

It lets an AI assistant (Claude Desktop, Claude Code, Cursor…) read your PV production, house consumption, battery and grid flows, browse the history, and, if you opt in, program the battery's time-of-use schedule.

> ⚠️ The Solplanet Cloud API is **undocumented**. It was reverse-engineered from the web front-end (see [`docs/solplanet-api.md`](docs/solplanet-api.md)) and may change without notice. Use the write tools carefully.

## Why it's light

- Single static Rust binary (~4 MB), no runtime to install.
- stdio transport: no open port, and the MCP client manages the process lifecycle.
- Single-threaded Tokio runtime. **~5 MB RSS**, 0 % CPU while idle (it blocks on stdin).
- No background polling: each tool call makes a handful of HTTPS requests, and that's it.
- Outputs are compact JSON with normalised units, so they don't flood the model's context.

## Install

Requires a Rust toolchain (`rustup`).

```sh
cargo install --git https://github.com/dauran/mcp-solplanet
# → ~/.cargo/bin/mcp-solplanet
```

Or from a clone: `cargo build --release` → `target/release/mcp-solplanet`.

## Credentials

The server logs in with your Solplanet Cloud account and keeps the session (token and `apitoken` cookie) in the macOS login keychain (service `mcp-solplanet`, account `session`), so that the next run reuses it instead of signing in again. It only signs in when there is no session yet or when Solplanet rejects it. That matters: Solplanet's sign-in is the fragile part of its API, and it has failed for hours (HTTP 504, `code 500`) while everything else, and the official app with its existing session, kept working. Off macOS the session stays in memory.

**macOS (recommended): keychain.** Store the password once:

```sh
security add-generic-password -s mcp-solplanet -a you@example.com -w
# prompts for the password
```

Then only `SOLPLANET_ACCOUNT` is needed in the client config: no secret in any JSON file.

Alternatives:

- `SOLPLANET_PASSWORD` env var (any OS);
- `SOLPLANET_TOKEN` + `SOLPLANET_APITOKEN`: the `localStorage.token` value and the `apitoken` cookie of a logged-in browser on cloud.solplanet.net (the API requires both). Skips login, but you'll need to replace them when they expire.

Check the setup from a terminal:

```sh
SOLPLANET_ACCOUNT=you@example.com mcp-solplanet --check
# ok: plant 1234567 / inverter UR020K… (psno …, max 20000 W)
# session: reused from the keychain, apitoken expires in 6.2 days
# {"pv":310.0,"pv_u":"W", …}
```

## Client configuration

### Claude Code

```sh
claude mcp add solplanet --scope user \
  -e SOLPLANET_ACCOUNT=you@example.com \
  -- ~/.cargo/bin/mcp-solplanet
```

### Claude Desktop: one-click extension (recommended)

```sh
./scripts/pack-mcpb.sh        # needs cargo + npx; builds target/mcp-solplanet.mcpb
open target/mcp-solplanet.mcpb
```

Claude Desktop shows an install dialog, then a settings form: account e-mail, password (stored in the macOS keychain by Claude Desktop; leave it empty to use the `security` keychain item above) and the opt-in switch for the write tools. Update it by re-running the script and opening the new bundle.

### Claude Desktop: manual config

Quit Claude Desktop first (⌘Q): it rewrites this file itself. Then edit `~/Library/Application Support/Claude/claude_desktop_config.json`:

```json
{
  "mcpServers": {
    "solplanet": {
      "command": "/Users/you/.cargo/bin/mcp-solplanet",
      "env": {
        "SOLPLANET_ACCOUNT": "you@example.com"
      }
    }
  }
}
```

Use an absolute path (no `~`). Add `"SOLPLANET_ALLOW_WRITE": "1"` to enable the control tools.

## Tools

| Tool | What it returns |
|---|---|
| `get_realtime` | PV, load, battery, grid power (W) and battery SOC (%), with charging/discharging and importing/exporting states |
| `get_today_summary` | Today's production and consumption split, self-consumption / self-sufficiency rates (day, month, year, total), savings, buy/sell prices, weather |
| `get_history` | `daily` (hourly kWh by default, or raw 10-min kW) incl. battery charge/discharge and SOC; `week` / `month` (kWh per day); `year` (per month); `total` (per year). Optional `series` filter. `totals_kwh` from the energy counters: PV (DC) and AC production, self-consumed, exported, net battery, consumption and import. Slots not measured yet are `null`, the one in progress is flagged in `notes` |
| `get_battery_config` | Battery work mode, charge/discharge SOC limits, the stored time-of-use plan of each weekday, custom-mode slots (decoded) |
| `get_device_status` | Inverter detail (AC power, MPPT strings, grid and backup phases, battery pack), its latest internal temperature, battery modules, battery alarms |
| `set_time_of_use_plan` ✍️ | Programs the TOU plan for given weekdays (e.g. grid charging during off-peak hours up to a target SOC) |
| `set_battery_mode` ✍️ | Switches the work mode (`self_consumption`, `backup`, `custom`, `time_of_use`, `off_grid`) and/or the SOC limits |

Conventions: `battery_w > 0` = discharging, `< 0` = charging. `grid_w > 0` = importing, `< 0` = exporting.

`get_history` time slots: a raw daily point `"09:00"` covers 09:00–09:10, an hourly one 09:00–10:00. `week`, `month` and `year` only hold days that are over: today shows in `daily` and `get_today_summary`. The totals come from counters and the daily series from power samples, so summing a series can be a few % off its total. Details in [`docs/solplanet-api.md`](docs/solplanet-api.md#history).

> **0.2.0 breaking change**: `get_history.totals_kwh` is now `production {ac, dc, self_consumed, exported, battery_net}` and `consumption {total, from_production, imported}`. The former `production.dc` was the AC output (Solplanet's own key is misnamed); `production.dc` is now the real PV (DC) energy.

### Write tools ✍️

The write tools are **not registered** unless `SOLPLANET_ALLOW_WRITE=1`. When enabled:

- they default to `dry_run: true` and return the exact command that would be sent. The model has to call them again with `dry_run: false`;
- inputs are validated before anything goes out: slots contiguous from 00:00 to 24:00, 6 max, 5-minute steps, power ≤ inverter max, target SOC within `[discharge_max, charge_max]`, `charge_max` ∈ [50, 100], `discharge_max` ∈ [10, 45];
- `set_battery_mode` is read-modify-write: it re-sends the battery brand/model/module count exactly as the inverter reports them;
- every write is followed by a read-back, which is included in the result;
- they carry MCP `destructiveHint` annotations, so clients ask for confirmation.

A TOU plan only applies once the battery is in `time_of_use` mode. `set_time_of_use_plan` warns you when it isn't.

## Use it as a library

The crate is also a library (`mcp_solplanet`): the same client and tools, without the stdio transport. A host such as an app builds the configuration itself, with the password it keeps in its own secret store, and runs the tools by name:

```rust
use mcp_solplanet::{client::Client, config::Config, server::SolplanetServer};

let cfg = Config {
    account: Some("you@example.com".to_owned()),
    password: Some(password_from_your_keychain),
    ..Config::default()
};
let server = SolplanetServer::new(Client::new(cfg)?);
let json = server.call("get_realtime", "{}").await?;
```

`Client::new` keeps the session in memory. To reuse it across launches, give the client your own secret store (`session::SecretStore`, one item named `session`): `Client::with_store(cfg, session::Store::host(your_store))`.

Nothing is read from the environment and `/usr/bin/security` is never run on that path. The write tools answer only with `allow_write: true`, and keep their `dry_run` default. `mcp-solplanet --tool <name> ['<json>']` runs the same call from a terminal. `mcp-solplanet --call <path> [key=value…]` sends one raw `GET` to explore the API (`{plant}`, `{isno}` and `{psno}` stand for the discovered station); it refuses the paths that change something.

## Environment

| Variable | Default | |
|---|---|---|
| `SOLPLANET_ACCOUNT` | | Account e-mail |
| `SOLPLANET_PASSWORD` | keychain | Password (macOS falls back to the keychain) |
| `SOLPLANET_KEYCHAIN_SERVICE` | `mcp-solplanet` | Keychain service name |
| `SOLPLANET_TOKEN` | | Pre-issued token, skips login |
| `SOLPLANET_APITOKEN` | | `apitoken` cookie that goes with `SOLPLANET_TOKEN` |
| `SOLPLANET_PLANT_ID` | first plant | Plant id |
| `SOLPLANET_ISNO` | first inverter | Inverter serial number |
| `SOLPLANET_ALLOW_WRITE` | off | `1` to expose the write tools |
| `SOLPLANET_BASE_URL` | `https://cloud.solplanet.net/api` | API base URL |
| `SOLPLANET_LOCALE` | `en_US` | `locale` header |
| `SOLPLANET_TIMEOUT_SECS` | `20` | HTTP timeout |

## Development

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

Commits follow [Conventional Commits](https://www.conventionalcommits.org).

## Roadmap

- Local dongle API (`http://<dongle>:8484/getdev.cgi`) for realtime data without the cloud.
- `setdefine` (custom mode weekly slots).
- Off-peak tariff (`peakValleyPrice*`) read/write.

## License

MIT
