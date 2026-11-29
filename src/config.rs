//! Runtime configuration, read once from the environment.
//!
//! Secrets are never required in the MCP client config: on macOS the password
//! is read from the login keychain through `/usr/bin/security`.

use std::env;

pub const DEFAULT_BASE_URL: &str = "https://cloud.solplanet.net/api";
pub const DEFAULT_KEYCHAIN_SERVICE: &str = "mcp-solplanet";

#[derive(Debug, Clone)]
pub struct Config {
    pub base_url: String,
    pub locale: String,
    /// Account e-mail (or phone) used to log in.
    pub account: Option<String>,
    /// Password from `SOLPLANET_PASSWORD`, if set. Otherwise the keychain is used.
    pub password: Option<String>,
    /// Pre-issued token (`localStorage.token` from a logged-in browser). Skips login.
    pub token: Option<String>,
    /// `apitoken` cookie matching `token` (the API requires both).
    pub apitoken: Option<String>,
    pub keychain_service: String,
    pub plant_id: Option<String>,
    pub isno: Option<String>,
    /// Write tools are only registered when this is true.
    pub allow_write: bool,
    pub timeout_secs: u64,
}

impl Config {
    pub fn from_env() -> Self {
        Self {
            base_url: var("SOLPLANET_BASE_URL")
                .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned())
                .trim_end_matches('/')
                .to_owned(),
            locale: var("SOLPLANET_LOCALE").unwrap_or_else(|| "en_US".to_owned()),
            account: var("SOLPLANET_ACCOUNT"),
            password: var("SOLPLANET_PASSWORD"),
            token: var("SOLPLANET_TOKEN"),
            apitoken: var("SOLPLANET_APITOKEN"),
            keychain_service: var("SOLPLANET_KEYCHAIN_SERVICE")
                .unwrap_or_else(|| DEFAULT_KEYCHAIN_SERVICE.to_owned()),
            plant_id: var("SOLPLANET_PLANT_ID"),
            isno: var("SOLPLANET_ISNO"),
            allow_write: var("SOLPLANET_ALLOW_WRITE")
                .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes")),
            timeout_secs: var("SOLPLANET_TIMEOUT_SECS")
                .and_then(|v| v.parse().ok())
                .unwrap_or(20),
        }
    }

    /// Resolve the password: env var first, then the macOS keychain.
    pub fn password(&self) -> Result<String, String> {
        if let Some(p) = &self.password {
            return Ok(p.clone());
        }
        let account = self
            .account
            .as_deref()
            .ok_or("SOLPLANET_ACCOUNT is not set (or set SOLPLANET_TOKEN to skip login)")?;
        keychain_password(&self.keychain_service, account)
    }
}

fn var(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        // An unset optional field of a Claude Desktop extension may arrive as the raw
        // `${user_config.x}` placeholder: treat it as unset.
        .filter(|v| !v.is_empty() && !v.starts_with("${"))
}

#[cfg(target_os = "macos")]
fn keychain_password(service: &str, account: &str) -> Result<String, String> {
    let out = std::process::Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", service, "-a", account, "-w"])
        .output()
        .map_err(|e| format!("cannot run /usr/bin/security: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "no keychain item for service '{service}' / account '{account}'. Create it with: \
             security add-generic-password -s {service} -a {account} -w"
        ));
    }
    let pw = String::from_utf8(out.stdout).map_err(|_| "keychain password is not UTF-8")?;
    Ok(pw.trim_end_matches(['\n', '\r']).to_owned())
}

#[cfg(not(target_os = "macos"))]
fn keychain_password(_service: &str, _account: &str) -> Result<String, String> {
    Err("SOLPLANET_PASSWORD is not set (keychain lookup is only available on macOS)".to_owned())
}
