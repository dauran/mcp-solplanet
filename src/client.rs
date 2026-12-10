//! Thin client for the (undocumented) Solplanet Cloud web API.
//!
//! Quirks handled here so the tools don't have to:
//! - HTTP 200 means nothing: success is `body.code == 200`.
//! - Auth needs both the `token` header and the `apitoken` cookie (a JWT), both
//!   returned by login. Missing/expired → HTTP 444 and/or `code: "I400xx"`
//!   (`I400MP` no token, `I400JR` no/invalid cookie) → one re-login + retry.
//! - Payload lives in `result` (most endpoints), `data` (login), `deviceList.data`
//!   (`storage/detail/v2`) or `map` (`warnOrErrorDetail`).
//! - Remote commands answer `code: 10012` when the dongle is offline.
//! - Writes pass everything in the query string, `cmd` being a JSON string.

use std::fmt;
use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde_json::Value;
use tokio::sync::{Mutex, OnceCell};

use crate::config::Config;
use crate::util::{find_scalar, num};

const CODE_OFFLINE: &str = "10012";
/// Auth failures: `I400MP` (no token), `I400JR` (missing/invalid `apitoken` cookie).
const CODE_AUTH_PREFIX: &str = "I400";

#[derive(Debug)]
pub enum ApiError {
    /// Authentication failed or the token was rejected even after a re-login.
    Auth(String),
    /// The inverter / dongle did not answer a remote command.
    Offline(String),
    /// Anything else (network, unexpected payload, business error).
    Other(String),
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiError::Auth(m) => write!(f, "authentication error: {m}"),
            ApiError::Offline(m) => write!(f, "inverter offline: {m}"),
            ApiError::Other(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for ApiError {}

pub type Result<T> = std::result::Result<T, ApiError>;

/// Identifiers needed by most endpoints, discovered once and cached.
#[derive(Debug, Clone)]
pub struct Station {
    pub plant_id: String,
    pub isno: String,
    pub psno: String,
    pub max_power_w: Option<f64>,
}

/// Credentials returned by login: `token` header + `apitoken` cookie.
#[derive(Clone, PartialEq, Eq)]
struct Session {
    token: String,
    apitoken: Option<String>,
}

pub struct Client {
    cfg: Config,
    http: reqwest::Client,
    session: Mutex<Option<Session>>,
    station: OnceCell<Station>,
}

impl Client {
    pub fn new(cfg: Config) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(cfg.timeout_secs))
            .user_agent(concat!("mcp-solplanet/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| ApiError::Other(format!("cannot build HTTP client: {e}")))?;
        let session = Mutex::new(cfg.token.clone().map(|token| Session {
            token,
            apitoken: cfg.apitoken.clone(),
        }));
        Ok(Self {
            cfg,
            http,
            session,
            station: OnceCell::new(),
        })
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub async fn get(&self, path: &str, params: &[(&str, String)]) -> Result<Value> {
        self.call(Method::GET, path, params).await
    }

    pub async fn post(&self, path: &str, params: &[(&str, String)]) -> Result<Value> {
        self.call(Method::POST, path, params).await
    }

    async fn call(&self, method: Method, path: &str, params: &[(&str, String)]) -> Result<Value> {
        let mut relogged = false;
        loop {
            let session = self.ensure_session().await?;
            match self
                .send(method.clone(), path, params, Some(&session))
                .await
            {
                Err(ApiError::Auth(msg)) if !relogged => {
                    // Session expired: drop it and log in again, once.
                    let mut guard = self.session.lock().await;
                    if guard.as_ref() == Some(&session) {
                        *guard = None;
                    }
                    drop(guard);
                    if !self.can_login() {
                        return Err(ApiError::Auth(format!(
                            "{msg} (SOLPLANET_TOKEN was rejected and no account is configured for re-login)"
                        )));
                    }
                    relogged = true;
                }
                other => return other,
            }
        }
    }

    fn can_login(&self) -> bool {
        self.cfg.account.is_some()
    }

    async fn ensure_session(&self) -> Result<Session> {
        let mut guard = self.session.lock().await;
        if let Some(s) = guard.as_ref() {
            return Ok(s.clone());
        }
        let s = self.login().await?;
        *guard = Some(s.clone());
        Ok(s)
    }

    async fn login(&self) -> Result<Session> {
        let account = self.cfg.account.clone().ok_or_else(|| {
            ApiError::Auth("set SOLPLANET_ACCOUNT (and a keychain item or SOLPLANET_PASSWORD), or SOLPLANET_TOKEN".into())
        })?;
        let password = self.cfg.password().map_err(ApiError::Auth)?;
        let params = [("account", account), ("password", password)];
        let data = self
            .send(Method::POST, "/user/login", &params, None)
            .await
            .map_err(|e| match e {
                ApiError::Other(m) => ApiError::Auth(m),
                e => e,
            })?;
        let field = |k: &str| {
            data.get(k)
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
        };
        let token = field("token")
            .ok_or_else(|| ApiError::Auth("login succeeded but no token in response".into()))?;
        Ok(Session {
            token,
            apitoken: field("apitoken"),
        })
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        params: &[(&str, String)],
        session: Option<&Session>,
    ) -> Result<Value> {
        let url = format!("{}{}", self.cfg.base_url, path);
        let mut req = self
            .http
            .request(method, &url)
            .query(params)
            .header("locale", &self.cfg.locale)
            .header("Accept", "application/json")
            .header("Content-Type", "application/json");
        if let Some(s) = session {
            req = req.header("token", &s.token);
            if let Some(api) = &s.apitoken {
                req = req.header("Cookie", format!("apitoken={api}"));
            }
        }
        // `without_url()`: the login URL carries the password in its query string.
        let resp = req
            .send()
            .await
            .map_err(|e| ApiError::Other(format!("{path}: {}", e.without_url())))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| ApiError::Other(format!("{path}: {}", e.without_url())))?;
        let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        interpret(path, status, body)
    }

    /// Plant id, inverter serial and `psno`, discovered on first use.
    pub async fn station(&self) -> Result<&Station> {
        self.station.get_or_try_init(|| self.discover()).await
    }

    async fn discover(&self) -> Result<Station> {
        let plant_id = match &self.cfg.plant_id {
            Some(id) => id.clone(),
            None => {
                let list = self
                    .get(
                        "/plant/plantList",
                        // Same query as the web front-end; result is an array of plants.
                        &[
                            ("own", "1".into()),
                            ("type", "1".into()),
                            ("name", String::new()),
                            ("state", "0".into()),
                        ],
                    )
                    .await?;
                find_scalar(&list, &["id", "plantId", "stationId", "stationid"]).ok_or_else(
                    || {
                        ApiError::Other(
                            "no plant found in /plant/plantList; set SOLPLANET_PLANT_ID".into(),
                        )
                    },
                )?
            }
        };
        let isno = match &self.cfg.isno {
            Some(s) => s.clone(),
            None => {
                let invs = self
                    .get(
                        "/plant/invList",
                        &[
                            ("current", "1".into()),
                            ("pageSize", "10".into()),
                            ("plantId", plant_id.clone()),
                        ],
                    )
                    .await?;
                find_scalar(&invs, &["isno"]).ok_or_else(|| {
                    ApiError::Other(
                        "no inverter found in /plant/invList; set SOLPLANET_ISNO".into(),
                    )
                })?
            }
        };
        let inv = self
            .get("/inverter/findOneByisno", &[("isno", isno.clone())])
            .await?;
        let psno = find_scalar(&inv, &["psno"])
            .ok_or_else(|| ApiError::Other(format!("no psno for inverter {isno}")))?;
        let max_power_w = inv.get("maxPower").and_then(num);
        Ok(Station {
            plant_id,
            isno,
            psno,
            max_power_w,
        })
    }

    /// Base parameters of every `tbremotecmd` call.
    pub async fn remote_base(&self) -> Result<Vec<(&'static str, String)>> {
        let s = self.station().await?;
        Ok(vec![
            ("id", s.plant_id.clone()),
            ("isno", s.isno.clone()),
            ("psno", s.psno.clone()),
        ])
    }

    /// `GET /tbremotecmd/remoteRead/{action}?…&cmd=<cmd>`
    pub async fn remote_read(&self, action: &str, cmd: &str) -> Result<Value> {
        let mut p = self.remote_base().await?;
        p.push(("cmd", cmd.to_owned()));
        self.get(&format!("/tbremotecmd/remoteRead/{action}"), &p)
            .await
    }

    /// `POST /tbremotecmd/remote/{action}?…&cmd=<JSON>`
    pub async fn remote_write(
        &self,
        action: &str,
        cmd: &Value,
        extra: &[(&'static str, String)],
    ) -> Result<Value> {
        let mut p = self.remote_base().await?;
        p.extend_from_slice(extra);
        p.push(("cmd", cmd.to_string()));
        self.post(&format!("/tbremotecmd/remote/{action}"), &p)
            .await
    }
}

/// Map an HTTP status + JSON envelope to a payload or a typed error.
fn interpret(path: &str, status: StatusCode, body: Value) -> Result<Value> {
    let code = body.get("code").map(|c| match c {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    });
    let msg = body
        .get("msg")
        .or_else(|| body.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    if status.as_u16() == 444
        || code
            .as_deref()
            .is_some_and(|c| c.starts_with(CODE_AUTH_PREFIX))
    {
        return Err(ApiError::Auth(format!("{path}: token rejected")));
    }
    match code.as_deref() {
        Some("200") if status.is_success() => Ok(payload(&body)),
        Some(CODE_OFFLINE) => Err(ApiError::Offline(format!(
            "{path}: the dongle/inverter did not answer (code 10012), retry later"
        ))),
        _ => Err(ApiError::Other(format!(
            "{path}: HTTP {}, code {}, {msg}",
            status.as_u16(),
            code.as_deref().unwrap_or("none")
        ))),
    }
}

/// The payload's key depends on the endpoint: `result` (most of them), `data` (login),
/// `deviceList.data` (`storage/detail/v2`) or `map` (`warnOrErrorDetail`).
fn payload(body: &Value) -> Value {
    ["/result", "/data", "/deviceList/data", "/map"]
        .into_iter()
        .find_map(|p| body.pointer(p).filter(|v| !v.is_null()))
        .cloned()
        .unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn payload_is_found_under_every_known_key() {
        let ok = |body| interpret("/x", StatusCode::OK, body).unwrap();
        let detail = ok(json!({"code": 200, "deviceList": {"data": {"soc": 47}}}));
        assert_eq!(detail, json!({"soc": 47}));
        let alarms = ok(json!({"code": 200, "map": {"battery_error_state": []}}));
        assert_eq!(alarms, json!({"battery_error_state": []}));
        let null_result = ok(json!({"code": 200, "result": null, "map": {"a": 1}}));
        assert_eq!(null_result, json!({"a": 1}));
        assert_eq!(ok(json!({"code": 200, "msg": "Success"})), Value::Null);
    }

    #[test]
    fn success_returns_result_or_data() {
        let ok = interpret(
            "/x",
            StatusCode::OK,
            json!({"code": 200, "result": {"a": 1}}),
        )
        .unwrap();
        assert_eq!(ok, json!({"a": 1}));
        let login = interpret(
            "/x",
            StatusCode::OK,
            json!({"code": 200, "data": {"token": "t"}}),
        )
        .unwrap();
        assert_eq!(login, json!({"token": "t"}));
    }

    #[test]
    fn http_200_with_business_error_is_an_error() {
        let e = interpret("/x", StatusCode::OK, json!({"code": 500, "msg": "boom"})).unwrap_err();
        assert!(matches!(e, ApiError::Other(m) if m.contains("code 500") && m.contains("boom")));
    }

    #[test]
    fn auth_and_offline_are_typed() {
        let auth = interpret("/x", StatusCode::from_u16(444).unwrap(), Value::Null).unwrap_err();
        assert!(matches!(auth, ApiError::Auth(_)));
        let auth2 = interpret("/x", StatusCode::OK, json!({"code": "I400MP"})).unwrap_err();
        assert!(matches!(auth2, ApiError::Auth(_)));
        let cookie = interpret("/x", StatusCode::OK, json!({"code": "I400JR"})).unwrap_err();
        assert!(matches!(cookie, ApiError::Auth(_)));
        let off = interpret(
            "/x",
            StatusCode::OK,
            json!({"code": 10012, "msg": "设备不在线"}),
        )
        .unwrap_err();
        assert!(matches!(off, ApiError::Offline(_)));
    }
}
