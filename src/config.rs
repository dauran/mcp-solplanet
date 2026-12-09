//! Runtime configuration.
//!
//! The binary reads it once from the environment ([`Config::from_env`]). Secrets are never
//! required in the MCP client config: on macOS the password is read from the login keychain
//! through `/usr/bin/security`.
//!
//! A host that embeds the library builds a [`Config`] itself (start from
//! [`Config::default`]) and passes the password it keeps in its own secret store: nothing
//! is read from the environment and `/usr/bin/security` is never run.

use std::env;

pub const DEFAULT_BASE_URL: &str = "https://cloud.solplanet.net/api";
pub const DEFAULT_KEYCHAIN_SERVICE: &str = "mcp-solplanet";
pub const DEFAULT_LOCALE: &str = "en_US";
pub const DEFAULT_TIMEOUT_SECS: u64 = 20;

#[derive(Debug, Clone)]
pub struct Config {
    pub base_url: String,
    pub locale: String,
    /// Account e-mail (or phone) used to log in.
    pub account: Option<String>,
    /// Password from `SOLPLANET_PASSWORD` or from the embedding host, if set. Otherwise the
    /// macOS keychain is used.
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

impl Default for Config {
    /// The defaults of the binary with an empty environment: no account, read-only.
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_owned(),
            locale: DEFAULT_LOCALE.to_owned(),
            account: None,
            password: None,
            token: None,
            apitoken: None,
            keychain_service: DEFAULT_KEYCHAIN_SERVICE.to_owned(),
            plant_id: None,
            isno: None,
            allow_write: false,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
        }
    }
}

impl Config {
    pub fn from_env() -> Self {
        Self {
            base_url: var("SOLPLANET_BASE_URL")
                .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned())
                .trim_end_matches('/')
                .to_owned(),
            locale: var("SOLPLANET_LOCALE").unwrap_or_else(|| DEFAULT_LOCALE.to_owned()),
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
                .unwrap_or(DEFAULT_TIMEOUT_SECS),
        }
    }

    /// Resolve the password: the one given in the configuration first, then the macOS
    /// login keychain (binary only: an embedding host always gives the password).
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
