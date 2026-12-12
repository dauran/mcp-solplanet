//! Where the session lives between two runs.
//!
//! Solplanet's sign-in is the fragile part of the API: it has answered HTTP 504 (gateway
//! time-out) or `code: 500` for hours while every other endpoint, and the official app with
//! its existing session, kept working. So the session (`token` + `apitoken`) is kept and
//! reused across processes, and the client only signs in when there is none or when the
//! server rejects it.
//!
//! - The binary keeps it in the macOS login keychain: service `Config::keychain_service`,
//!   account `session` (the password item's account is an e-mail, so the two never meet).
//! - A host that embeds the library gives its own [`SecretStore`] (one item, `session`).
//! - Otherwise it stays in memory, for the life of the process.
//!
//! The stored value is tied to the account it was obtained with: a session of another
//! account is ignored.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

/// Keychain account (and host item) of the session.
pub const ITEM: &str = "session";

/// Prefix of the stored value: a version tag, and a guarantee that it never starts with
/// `-`, which `security` would read as an option.
const TAG: &str = "v1";

/// What the API needs on every request: the `token` header and the `apitoken` cookie.
#[derive(Clone, PartialEq, Eq)]
pub struct Session {
    pub token: String,
    pub apitoken: Option<String>,
}

// Never print a token.
impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session").finish_non_exhaustive()
    }
}

impl Session {
    /// The `exp` claim of the `apitoken` JWT (Unix seconds), when it has one. Only shown to
    /// the user: the client never refuses a session on its own, the server decides.
    pub fn expires_at(&self) -> Option<i64> {
        let payload = self.apitoken.as_deref()?.split('.').nth(1)?;
        let claims: Value = serde_json::from_slice(&b64url_decode(payload)?).ok()?;
        claims.get("exp")?.as_i64()
    }

    /// `v1.<hex of {"account","token","apitoken"}>`: only `[0-9a-z.]`, no quoting needed.
    fn encode(&self, account: &str) -> String {
        let value = json!({
            "account": account,
            "token": self.token,
            "apitoken": self.apitoken,
        });
        format!("{TAG}.{}", hex(value.to_string().as_bytes()))
    }

    /// The session in `text`, if it was obtained with `account`.
    fn decode(text: &str, account: &str) -> Option<Self> {
        let (TAG, body) = text.trim().split_once('.')? else {
            return None;
        };
        let value: Value = serde_json::from_slice(&unhex(body)?).ok()?;
        if value.get("account")?.as_str()? != account {
            return None;
        }
        let token = value.get("token")?.as_str().filter(|t| !t.is_empty())?;
        Some(Session {
            token: token.to_owned(),
            apitoken: value
                .get("apitoken")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .map(str::to_owned),
        })
    }
}

/// A secret store brought by the host that embeds the library (an app's own keychain). It
/// keeps one small named value, [`ITEM`], between two runs. The value is opaque ASCII and
/// a secret: keep it where a password would be kept, out of logs and error messages.
pub trait SecretStore: Send + Sync {
    /// The value of `item`, `Ok(None)` when there is none.
    fn read(&self, item: &str) -> Result<Option<String>, String>;
    /// Create or replace `item`.
    fn write(&self, item: &str, value: &str) -> Result<(), String>;
    /// Remove `item`. Returns whether there was one.
    fn delete(&self, item: &str) -> Result<bool, String>;
}

#[derive(Clone)]
pub enum Store {
    /// For the life of the process only. Shared between clones.
    Memory(Arc<Mutex<Option<String>>>),
    /// The macOS login keychain: survives restarts, shared between processes.
    Keychain { service: String },
    /// The embedding host's own secret store.
    Host(Arc<dyn SecretStore>),
}

impl Default for Store {
    fn default() -> Self {
        Store::Memory(Arc::default())
    }
}

impl Store {
    /// The login keychain, under `service` (letters, digits, `.`, `_` and `-` only).
    pub fn keychain(service: &str) -> Result<Self, String> {
        let valid = !service.is_empty()
            && !service.starts_with('-')
            && service
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
        if !valid {
            return Err(format!(
                "keychain service '{service}': only letters, digits, '.', '_' and '-'"
            ));
        }
        Ok(Store::Keychain {
            service: service.to_owned(),
        })
    }

    pub fn host(store: Arc<dyn SecretStore>) -> Self {
        Store::Host(store)
    }

    /// Whether a session saved here outlives the process.
    pub fn persistent(&self) -> bool {
        !matches!(self, Store::Memory(_))
    }

    fn read(&self) -> Result<Option<String>, String> {
        match self {
            Store::Memory(m) => Ok(lock(m).clone()),
            Store::Keychain { service } => keychain_read(service, ITEM),
            Store::Host(h) => h.read(ITEM),
        }
    }

    fn write(&self, value: &str) -> Result<(), String> {
        match self {
            Store::Memory(m) => {
                *lock(m) = Some(value.to_owned());
                Ok(())
            }
            Store::Keychain { service } => keychain_write(service, ITEM, value),
            Store::Host(h) => h.write(ITEM, value),
        }
    }

    /// The session another run left for `account`, if any.
    pub fn load(&self, account: &str) -> Result<Option<Session>, String> {
        Ok(self.read()?.and_then(|raw| Session::decode(&raw, account)))
    }

    pub fn save(&self, account: &str, session: &Session) -> Result<(), String> {
        self.write(&session.encode(account))
    }

    /// Drop a session the server no longer accepts. Returns whether there was one.
    pub fn forget(&self) -> Result<bool, String> {
        match self {
            Store::Memory(m) => Ok(lock(m).take().is_some()),
            Store::Keychain { service } => keychain_delete(service, ITEM),
            Store::Host(h) => h.delete(ITEM),
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

/// Base64url without padding (a JWT segment).
fn b64url_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in text.trim_end_matches('=').bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

#[cfg(target_os = "macos")]
const SECURITY: &str = "/usr/bin/security";
/// Exit status of `security` when the item does not exist (`errSecItemNotFound`).
#[cfg(target_os = "macos")]
const NOT_FOUND: i32 = 44;

#[cfg(target_os = "macos")]
fn keychain_read(service: &str, account: &str) -> Result<Option<String>, String> {
    let out = std::process::Command::new(SECURITY)
        .args(["find-generic-password", "-s", service, "-a", account, "-w"])
        .output()
        .map_err(|e| format!("cannot run {SECURITY}: {e}"))?;
    if out.status.code() == Some(NOT_FOUND) {
        return Ok(None);
    }
    if !out.status.success() {
        return Err(format!(
            "cannot read the keychain item '{service}' / '{account}' ({})",
            out.status
        ));
    }
    let value = String::from_utf8(out.stdout).map_err(|_| "keychain item is not UTF-8")?;
    Ok(Some(value.trim_end_matches(['\n', '\r']).to_owned()))
}

/// `security -i` reads its command from stdin, which keeps the value out of the process
/// list. The value needs no quoting (see `Session::encode`).
#[cfg(target_os = "macos")]
fn keychain_write(service: &str, account: &str, value: &str) -> Result<(), String> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let child = Command::new(SECURITY)
        .arg("-i")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Ok(mut child) = child {
        if let Some(mut stdin) = child.stdin.take() {
            let command = format!("add-generic-password -U -s {service} -a {account} -w {value}\n");
            // A failure shows up in the read-back below.
            let _ = stdin.write_all(command.as_bytes());
        }
        let _ = child.wait();
    }
    if keychain_read(service, account).ok().flatten().as_deref() == Some(value) {
        Ok(())
    } else {
        Err(format!(
            "the keychain item '{service}' / '{account}' could not be written"
        ))
    }
}

#[cfg(target_os = "macos")]
fn keychain_delete(service: &str, account: &str) -> Result<bool, String> {
    let status = std::process::Command::new(SECURITY)
        .args(["delete-generic-password", "-s", service, "-a", account])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|e| format!("cannot run {SECURITY}: {e}"))?;
    match status.code() {
        Some(0) => Ok(true),
        Some(NOT_FOUND) => Ok(false),
        _ => Err(format!(
            "{SECURITY} delete-generic-password failed ({status})"
        )),
    }
}

#[cfg(not(target_os = "macos"))]
const NO_KEYCHAIN: &str = "the keychain is only available on macOS";

#[cfg(not(target_os = "macos"))]
fn keychain_read(_service: &str, _account: &str) -> Result<Option<String>, String> {
    Err(NO_KEYCHAIN.to_owned())
}

#[cfg(not(target_os = "macos"))]
fn keychain_write(_service: &str, _account: &str, _value: &str) -> Result<(), String> {
    Err(NO_KEYCHAIN.to_owned())
}

#[cfg(not(target_os = "macos"))]
fn keychain_delete(_service: &str, _account: &str) -> Result<bool, String> {
    Err(NO_KEYCHAIN.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn session() -> Session {
        Session {
            token: "0123456789abcdef0123456789abcdef".into(),
            apitoken: Some("eyJhbGciOiJIUzI1NiJ9.eyJleHAiOjE3OTc0MDQ4MDB9.c2ln-_x".into()),
        }
    }

    #[test]
    fn roundtrips_in_a_safe_form_and_only_for_its_account() {
        let s = session();
        let encoded = s.encode("you@example.com");
        assert!(encoded.starts_with("v1."));
        assert!(
            encoded
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c) || c == '.' || c == 'v'),
            "{encoded}"
        );
        assert!(!encoded.contains("example"));
        assert_eq!(Session::decode(&encoded, "you@example.com"), Some(s));
        assert_eq!(Session::decode(&encoded, "someone@example.com"), None);
        for bad in ["", "v1.", "v1.zz", "v2.7b7d", "v1.7b7d", "garbage"] {
            assert_eq!(Session::decode(bad, "you@example.com"), None, "{bad}");
        }
    }

    #[test]
    fn reads_the_expiry_of_the_apitoken() {
        assert_eq!(session().expires_at(), Some(1_797_404_800));
        let no_cookie = Session {
            apitoken: None,
            ..session()
        };
        assert_eq!(no_cookie.expires_at(), None);
    }

    #[test]
    fn debug_is_silent() {
        assert!(!format!("{:?}", session()).contains("0123"));
    }

    #[derive(Default)]
    struct MapStore(Mutex<BTreeMap<String, String>>);

    impl SecretStore for MapStore {
        fn read(&self, item: &str) -> Result<Option<String>, String> {
            Ok(self.0.lock().unwrap().get(item).cloned())
        }
        fn write(&self, item: &str, value: &str) -> Result<(), String> {
            self.0
                .lock()
                .unwrap()
                .insert(item.to_owned(), value.to_owned());
            Ok(())
        }
        fn delete(&self, item: &str) -> Result<bool, String> {
            Ok(self.0.lock().unwrap().remove(item).is_some())
        }
    }

    #[test]
    fn host_store_keeps_one_item_shared_between_runs() {
        let map = Arc::new(MapStore::default());
        let store = Store::host(map.clone());
        assert!(store.persistent());
        assert_eq!(store.load("you@example.com"), Ok(None));
        store.save("you@example.com", &session()).unwrap();
        let other_run = Store::host(map.clone());
        assert_eq!(other_run.load("you@example.com"), Ok(Some(session())));
        assert_eq!(map.0.lock().unwrap().keys().collect::<Vec<_>>(), [ITEM]);
        assert_eq!(other_run.forget(), Ok(true));
        assert_eq!(store.load("you@example.com"), Ok(None));
        assert_eq!(store.forget(), Ok(false));
    }

    #[test]
    fn memory_store_is_shared_between_clones() {
        let a = Store::default();
        let b = a.clone();
        assert!(!a.persistent());
        a.save("x", &session()).unwrap();
        assert_eq!(b.load("x"), Ok(Some(session())));
    }

    #[test]
    fn keychain_service_is_checked() {
        assert!(Store::keychain("mcp-solplanet").is_ok());
        for bad in ["", "-s", "bad service", "a;b"] {
            assert!(Store::keychain(bad).is_err(), "{bad}");
        }
    }
}
