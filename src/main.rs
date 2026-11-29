//! mcp-solplanet: a small local MCP server (stdio) for the Solplanet Cloud API.

mod client;
mod config;
mod schedule;
mod server;
mod util;

use rmcp::{ServiceExt, transport::stdio};

use crate::{client::Client, config::Config, server::SolplanetServer};

const HELP: &str = concat!(
    "mcp-solplanet ",
    env!("CARGO_PKG_VERSION"),
    "\n\nLocal MCP server (stdio) for the Solplanet Cloud API.\n\
Meant to be launched by an MCP client (Claude Desktop, Claude Code, Cursor…).\n\n\
Environment:\n\
  SOLPLANET_ACCOUNT           account e-mail used to log in\n\
  SOLPLANET_PASSWORD          password (optional on macOS: read from the keychain)\n\
  SOLPLANET_KEYCHAIN_SERVICE  keychain service name (default: mcp-solplanet)\n\
  SOLPLANET_TOKEN             pre-issued token, skips login\n\
  SOLPLANET_APITOKEN          `apitoken` cookie that goes with SOLPLANET_TOKEN\n\
  SOLPLANET_PLANT_ID          plant id (default: first plant of the account)\n\
  SOLPLANET_ISNO              inverter serial (default: first inverter of the plant)\n\
  SOLPLANET_ALLOW_WRITE       1 to expose the battery control tools (default: off)\n\
  SOLPLANET_BASE_URL          API base (default: https://cloud.solplanet.net/api)\n\
  SOLPLANET_TIMEOUT_SECS      HTTP timeout (default: 20)\n\n\
Options:\n\
  --check    log in, discover the plant and print a realtime snapshot, then exit\n\
  --version  print version\n"
);

fn main() {
    if let Err(e) = run() {
        eprintln!("mcp-solplanet: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let arg = std::env::args().nth(1);
    match arg.as_deref() {
        Some("-h" | "--help") => {
            print!("{HELP}");
            return Ok(());
        }
        Some("-V" | "--version") => {
            println!("mcp-solplanet {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        _ => {}
    }

    // Single-threaded runtime: the server mostly waits on stdin and on the cloud,
    // no need for one worker thread per core.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let client = Client::new(Config::from_env())?;
        if arg.as_deref() == Some("--check") {
            return check(&client).await;
        }
        let service = SolplanetServer::new(client).serve(stdio()).await?;
        service.waiting().await?;
        Ok(())
    })
}

/// `--check`: sanity test from a terminal, before wiring the server into a client.
async fn check(client: &Client) -> Result<(), Box<dyn std::error::Error>> {
    let s = client.station().await?;
    eprintln!(
        "ok: plant {} / inverter {} (psno {}, max {} W)",
        s.plant_id,
        s.isno,
        s.psno,
        s.max_power_w.map_or("?".into(), |w| w.to_string())
    );
    let flow = client
        .get("/plant/plantDetailFlow", &[("plantId", s.plant_id.clone())])
        .await?;
    println!("{flow}");
    Ok(())
}
