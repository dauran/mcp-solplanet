//! mcp-solplanet: a small local MCP server (stdio) for the Solplanet Cloud API.

use mcp_solplanet::{
    client::{Client, Origin},
    config::Config,
    server::SolplanetServer,
    session::Store,
    util::compact,
};
use std::io::IsTerminal;

use rmcp::{ServiceExt, transport::stdio};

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
  --check              log in, discover the plant and print a realtime snapshot, then exit\n\
  --tool <name> [json]  run one tool and print what an MCP client would get\n\
  --call <path> [k=v…]  one raw GET, to explore the API ({plant}, {isno}, {psno} in a\n\
                       value stand for the discovered station); never a write\n\
  --version            print version\n"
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
        Some(other) if !is_known(other) => {
            // Never fall back on the server: it would sit waiting on stdin, which looks
            // like a hang from a terminal.
            return Err(format!("unknown option '{other}' (see --help)").into());
        }
        None if std::io::stdin().is_terminal() => {
            eprintln!(
                "mcp-solplanet: waiting for an MCP client on stdin (Ctrl-C to quit, --help for \
                 the terminal options)"
            );
        }
        _ => {}
    }

    // Single-threaded runtime: the server mostly waits on stdin and on the cloud,
    // no need for one worker thread per core.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let cfg = Config::from_env();
        let store = session_store(&cfg);
        let client = Client::with_store(cfg, store)?;
        if arg.as_deref() == Some("--check") {
            return check(&client).await;
        }
        if arg.as_deref() == Some("--call") {
            return call(&client).await;
        }
        let server = SolplanetServer::new(client);
        if arg.as_deref() == Some("--tool") {
            let name = std::env::args().nth(2).ok_or("--tool needs a tool name")?;
            let arguments = std::env::args().nth(3).unwrap_or_else(|| "{}".to_owned());
            println!("{}", server.call(&name, &arguments).await?);
            return Ok(());
        }
        let service = server.serve(stdio()).await?;
        service.waiting().await?;
        Ok(())
    })
}

/// Where the session is kept between runs: the login keychain on macOS, so that a new
/// process does not sign in again (Solplanet's sign-in is the part of the API that fails).
fn session_store(cfg: &Config) -> Store {
    if cfg!(target_os = "macos") {
        match Store::keychain(&cfg.keychain_service) {
            Ok(store) => return store,
            Err(e) => eprintln!("mcp-solplanet: {e}; the session stays in memory"),
        }
    }
    Store::default()
}

/// The options that do something; anything else is refused.
fn is_known(arg: &str) -> bool {
    matches!(arg, "--check" | "--call" | "--tool")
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
    if let Some((origin, expires_at)) = client.session_info().await {
        let origin = match origin {
            Origin::Configured => "SOLPLANET_TOKEN",
            Origin::Stored => "reused from the keychain",
            Origin::SignedIn => "new sign-in",
        };
        let days = expires_at.map(|exp| {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            format!(
                ", apitoken expires in {:.1} days",
                (exp - now) as f64 / 86_400.0
            )
        });
        eprintln!("session: {origin}{}", days.unwrap_or_default());
    }
    let flow = client
        .get("/plant/plantDetailFlow", &[("plantId", s.plant_id.clone())])
        .await?;
    println!("{flow}");
    Ok(())
}

/// Path fragments of the endpoints that change something: `--call` refuses them, even
/// though it only ever sends a `GET`.
const WRITES: &[&str] = &[
    "/remote/", "set", "save", "update", "delete", "create", "cancel", "share", "add", "upload",
    "recalc",
];

/// Keys that never leave the process, whatever the endpoint.
const SECRETS: &[&str] = &["portkey", "apitoken", "token", "password"];

fn is_write(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    WRITES.iter().any(|w| path.contains(w))
}

/// `--call <path> [key=value…]`: one raw `GET`, to see what an endpoint really answers
/// before a tool is built on it.
async fn call(client: &Client) -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(2);
    let path = args
        .next()
        .ok_or("--call needs a path, e.g. /plant/invList")?;
    if !path.starts_with('/') {
        return Err("the path starts with '/', e.g. /plant/invList".into());
    }
    if is_write(&path) {
        return Err(format!("{path} looks like a write: --call only reads").into());
    }
    let s = client.station().await?;
    let mut params: Vec<(&str, String)> = Vec::new();
    let pairs: Vec<String> = args.collect();
    for pair in &pairs {
        let (key, value) = pair
            .split_once('=')
            .ok_or_else(|| format!("'{pair}': parameters are key=value"))?;
        let value = value
            .replace("{plant}", &s.plant_id)
            .replace("{isno}", &s.isno)
            .replace("{psno}", &s.psno);
        params.push((key, value));
    }
    let answer = client.get(&path, &params).await?;
    println!("{}", compact(answer, SECRETS));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{is_known, is_write};

    #[test]
    fn only_the_documented_options_are_known() {
        for arg in ["--check", "--call", "--tool"] {
            assert!(is_known(arg), "{arg}");
        }
        for arg in ["--calls", "-c", "call", "--help-me", ""] {
            assert!(!is_known(arg), "{arg}");
        }
    }

    #[test]
    fn call_refuses_what_looks_like_a_write() {
        for path in [
            "/tbremotecmd/remote/setbattery",
            "/plant/setHighFlush",
            "/plant/peakValleyPriceSave",
            "/plant/delete",
            "/plant/reCalcInverter",
        ] {
            assert!(is_write(path), "{path}");
        }
        for path in [
            "/plant/invList",
            "/plant/storage/detail/v2",
            "/tbremotecmd/remoteRead/getchargeplan",
        ] {
            assert!(!is_write(path), "{path}");
        }
    }
}
