use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow, bail, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{Signer, SigningKey, pkcs8::EncodePublicKey};
use rand::{RngCore, rngs::OsRng};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::time::{Instant, sleep};

const ROTATION_MARGIN_SECS: u64 = 60;
const MAX_POLL_BACKOFF: Duration = Duration::from_secs(30);
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

pub struct DeviceKey(SigningKey);

fn owner_matches(file_uid: u32, directory_uid: u32) -> bool {
    file_uid == directory_uid
}

/// Device-login poll interval: the relay's value clamped to 2..=300 s. Debug builds let tests
/// replace it with SCV_CALL_TEST_RELAY_POLL_INTERVAL_MS so enrollment tests do not wait the 2 s
/// product floor per poll; release builds ignore the variable.
fn enrollment_poll_interval(relay_secs: Option<u64>) -> Duration {
    if cfg!(debug_assertions)
        && let Some(ms) = std::env::var("SCV_CALL_TEST_RELAY_POLL_INTERVAL_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
    {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(relay_secs.unwrap_or(2).clamp(2, 300))
}

fn slow_down_delay(current: Duration, interval: Duration) -> Duration {
    current
        .saturating_mul(2)
        .max(interval)
        .min(MAX_POLL_BACKOFF.max(interval))
}

fn approve_device_hint(kid: &str) -> String {
    format!("approve device {}", kid.chars().take(8).collect::<String>())
}

fn is_leftover_temp(name: &str) -> bool {
    ["session", "account", "device"].iter().any(|stem| {
        name.strip_prefix(stem)
            .and_then(|rest| rest.strip_prefix('.'))
            .is_some_and(|nonce| {
                nonce.len() == 32
                    && nonce
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            })
    })
}

fn read_private<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        meta.is_file() && meta.permissions().mode() & 0o077 == 0,
        "insecure relay file"
    );
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("relay file has no parent directory"))?;
    let parent_meta = fs::symlink_metadata(parent)?;
    ensure!(
        owner_matches(meta.uid(), parent_meta.uid()),
        "insecure relay file owner"
    );
    serde_json::from_slice(&fs::read(path)?)
        .map(Some)
        .map_err(|_| anyhow!("invalid relay state"))
}

fn write_private(path: &Path, value: &impl Serialize, create_only: bool) -> Result<()> {
    let tmp = path.with_extension(fresh_nonce());
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| -> Result<()> {
        file.write_all(&serde_json::to_vec(value)?)?;
        file.sync_all()?;
        if create_only {
            match fs::hard_link(&tmp, path) {
                Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
                other => other?,
            }
        } else {
            fs::rename(&tmp, path)?;
        }
        File::open(path.parent().unwrap().join("."))?.sync_all()?;
        Ok(())
    })();
    if create_only || result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

impl DeviceKey {
    pub fn load_or_create(path: &Path) -> Result<Self> {
        let seed: [u8; 32] = match read_private(path)? {
            Some(seed) => seed,
            None => {
                write_private(path, &SigningKey::generate(&mut OsRng).to_bytes(), true)?;
                read_private(path)?.ok_or_else(|| anyhow!("missing relay device key"))?
            }
        };
        Ok(Self(SigningKey::from_bytes(&seed)))
    }

    pub fn kid(&self) -> String {
        let der = self
            .0
            .verifying_key()
            .to_public_key_der()
            .expect("Ed25519 SPKI");
        URL_SAFE_NO_PAD.encode(Sha256::digest(der.as_bytes()))[..16].to_owned()
    }

    pub fn public_jwk(&self) -> Value {
        json!({"kty":"OKP","crv":"Ed25519","x":URL_SAFE_NO_PAD.encode(self.0.verifying_key().as_bytes())})
    }

    pub fn sign_request(
        &self,
        method: &str,
        path: &str,
        body: &[u8],
        ts: u64,
        nonce: &str,
    ) -> String {
        let method = method.to_ascii_uppercase();
        let path = path.split('?').next().unwrap_or_default();
        let input = format!(
            "v1\n{ts}\n{nonce}\n{method}\n{path}\n{:x}",
            Sha256::digest(body)
        );
        URL_SAFE_NO_PAD.encode(self.0.sign(input.as_bytes()).to_bytes())
    }
}

pub fn fresh_nonce() -> String {
    let mut bytes = [0; 24];
    OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RelayAccount {
    pub origin: String,
    pub user_id: String,
    pub channel_id: String,
}

#[derive(Debug, Clone)]
pub struct Enrollment {
    login_id: String,
    pub user_code: String,
    pub verification_uri: String,
    interval: Duration,
    deadline: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnrollmentStatus {
    WaitingBrowser,
    WaitingDevice,
}

#[derive(Serialize, Deserialize)]
struct Session {
    origin: String,
    user_id: String,
    kid: String,
    session_token: String,
    refresh_token: String,
    expires_at: u64,
    #[serde(default)]
    rotated_short: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionAction {
    Use,
    Rotate,
    Issue,
}

fn choose_session_action(
    now: u64,
    expires_at: u64,
    rotated_short: bool,
    invalid: bool,
) -> SessionAction {
    let remaining = expires_at.saturating_sub(now);
    if rotated_short && remaining == 0 {
        return SessionAction::Issue;
    }
    if invalid {
        return SessionAction::Rotate;
    }
    if remaining > ROTATION_MARGIN_SECS || rotated_short {
        SessionAction::Use
    } else {
        SessionAction::Rotate
    }
}

pub struct RelayAuth {
    dir: PathBuf,
    origin: String,
    key: Arc<DeviceKey>,
    client: reqwest::Client,
    account: Mutex<Option<RelayAccount>>,
    identity: Mutex<Option<(String, u64)>>,
    session_expires_at: Mutex<Option<u64>>,
    invalid: AtomicBool,
    stopped: Mutex<Option<PermanentRelayError>>,
}

fn field(value: &Value, name: &str) -> Result<String> {
    value[name]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(String::from)
        .ok_or_else(|| anyhow!("missing relay response field: {name}"))
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct RelayError(&'static str);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PermanentRelayError {
    #[error("device revoked; run `scv-call relay login --new-key`")]
    DeviceRevoked,
    #[error("relay access forbidden")]
    Forbidden,
    #[error("relay origin forbidden; check relay origin configuration")]
    OriginForbidden,
    #[error("relay endpoint not found; check relay URL or update scv-call")]
    NotFound,
    #[error("relay rejected request as invalid input")]
    InvalidInput,
    #[error("relay grant invalid; run `scv-call relay login`")]
    InvalidGrant,
}

impl RelayAuth {
    /// Forget the device key, account and sessions in `state_dir` so the
    /// next `open` creates a new key. Needed after the relay revokes the key
    /// (`SCV_DEVICE_REVOKED`), which requires enrolling a new one.
    pub fn forget(state_dir: &Path) -> anyhow::Result<()> {
        let dir = state_dir.join("relay");
        for name in ["session.json", "account.json", "device.json"] {
            match fs::remove_file(dir.join(name)) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.into()),
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if !is_leftover_temp(name) || !entry.file_type()?.is_file() {
                continue;
            }
            match fs::remove_file(entry.path()) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }
        Ok(())
    }

    /// Origin of the enrolled account in `state_dir`, if any. Lets callers
    /// reopen an account enrolled with a non-default origin.
    pub fn enrolled_origin(state_dir: &Path) -> anyhow::Result<Option<String>> {
        let account: Option<RelayAccount> =
            read_private(&state_dir.join("relay").join("account.json"))?;
        Ok(account.map(|account| account.origin))
    }

    pub fn open(state_dir: &Path, origin: &str) -> Result<Self> {
        let url = url::Url::parse(origin)?;
        ensure!(
            url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none()
                && (url.scheme() == "https"
                    || (url.scheme() == "http"
                        && matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost")))),
            "expected HTTPS relay origin"
        );
        let origin = url.origin().ascii_serialization();
        let dir = state_dir.join("relay");
        fs::create_dir_all(&dir)?;
        ensure!(
            fs::symlink_metadata(&dir)?.is_dir(),
            "invalid relay directory"
        );
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        let account: Option<RelayAccount> = read_private(&dir.join("account.json"))?;
        if let Some(account) = &account {
            ensure!(
                account.origin == origin,
                "relay origin differs from enrolled account"
            );
        }
        Ok(Self {
            key: Arc::new(DeviceKey::load_or_create(&dir.join("device.json"))?),
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(20))
                .build()?,
            dir,
            origin,
            account: Mutex::new(account),
            identity: Mutex::new(None),
            session_expires_at: Mutex::new(None),
            invalid: AtomicBool::new(false),
            stopped: Mutex::new(None),
        })
    }

    pub fn account(&self) -> Option<RelayAccount> {
        self.account.lock().unwrap().clone()
    }

    pub fn key(&self) -> Arc<DeviceKey> {
        self.key.clone()
    }

    /// The permanent error that stopped this auth instance, if any.
    pub fn permanent_error(&self) -> Option<PermanentRelayError> {
        *self.stopped.lock().unwrap()
    }

    async fn lock(&self) -> Result<File> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(self.dir.join("session.lock"))?;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(std::fs::TryLockError::WouldBlock) => sleep(Duration::from_millis(50)).await,
                Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
            }
        }
    }

    fn stop_with(&self, error: PermanentRelayError) -> anyhow::Error {
        *self.stopped.lock().unwrap() = Some(error);
        error.into()
    }

    async fn post(&self, path: &str, value: Value, owner: Option<&str>) -> Result<Value> {
        if let Some(error) = *self.stopped.lock().unwrap() {
            return Err(error.into());
        }
        let body = serde_json::to_vec(&value)?;
        for attempt in 0..3 {
            let ts = now_secs();
            let nonce = fresh_nonce();
            let signature = self.key.sign_request("POST", path, &body, ts, &nonce);
            let mut req = self
                .client
                .post(format!("{}{path}", self.origin))
                .header("Content-Type", "application/json")
                .header("X-SCV-Key-Id", self.key.kid())
                .header("X-SCV-Timestamp", ts.to_string())
                .header("X-SCV-Nonce", nonce)
                .header("X-SCV-Signature", signature);
            if let Some(user) = owner {
                req = req.header("X-SCV-User-Id", user);
            }
            let mut res = req
                .body(body.clone())
                .send()
                .await
                .map_err(|_| anyhow!("relay request failed"))?;
            let status = res.status().as_u16();
            if matches!(status, 429 | 503) && attempt < 2 {
                let delay = res
                    .headers()
                    .get("retry-after")
                    .and_then(|h| h.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(5)
                    .max(5 << attempt);
                ensure!(delay <= 300, "relay retry deferred");
                sleep(Duration::from_secs(delay)).await;
                continue;
            }
            if let Some(length) = res
                .headers()
                .get(reqwest::header::CONTENT_LENGTH)
                .and_then(|h| h.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
            {
                ensure!(
                    length <= MAX_RESPONSE_BYTES as u64,
                    "invalid relay response (HTTP {status})"
                );
            }
            let mut body_bytes = Vec::new();
            loop {
                let chunk = res
                    .chunk()
                    .await
                    .map_err(|_| anyhow!("invalid relay response (HTTP {status})"))?;
                let Some(chunk) = chunk else {
                    break;
                };
                ensure!(
                    body_bytes.len() + chunk.len() <= MAX_RESPONSE_BYTES,
                    "invalid relay response (HTTP {status})"
                );
                body_bytes.extend_from_slice(&chunk);
            }
            let response = serde_json::from_slice::<Value>(&body_bytes)
                .map_err(|_| anyhow!("invalid relay response (HTTP {status})"))?;
            if status == 200 {
                return Ok(response);
            }
            match (status, response["error"].as_str()) {
                (401, Some("SCV_UNAUTHORIZED")) => {
                    return Err(RelayError("SCV_UNAUTHORIZED").into());
                }
                (401, Some("SCV_DEVICE_REVOKED")) => {
                    return Err(self.stop_with(PermanentRelayError::DeviceRevoked));
                }
                (403, Some("SCV_FORBIDDEN")) => {
                    return Err(self.stop_with(PermanentRelayError::Forbidden));
                }
                (403, Some("SCV_ORIGIN_FORBIDDEN")) => {
                    return Err(self.stop_with(PermanentRelayError::OriginForbidden));
                }
                (404, Some("SCV_NOT_FOUND")) => {
                    return Err(self.stop_with(PermanentRelayError::NotFound));
                }
                (400, Some("SCV_INVALID_INPUT")) => {
                    return Err(self.stop_with(PermanentRelayError::InvalidInput));
                }
                (400, Some("SCV_INVALID_GRANT")) => {
                    return Err(self.stop_with(PermanentRelayError::InvalidGrant));
                }
                _ => bail!("relay request rejected (HTTP {status})"),
            }
        }
        unreachable!()
    }

    pub async fn start_enrollment(&self) -> Result<Enrollment> {
        let start = self
            .post(
                "/auth/app/login",
                json!({"device_key":self.key.public_jwk()}),
                None,
            )
            .await?;
        Ok(Enrollment {
            login_id: field(&start, "login_id")?,
            user_code: field(&start, "user_code")?,
            verification_uri: field(&start, "verification_uri")?,
            interval: enrollment_poll_interval(start["interval"].as_u64()),
            deadline: Instant::now()
                + Duration::from_secs(start["expires_in"].as_u64().unwrap_or(300).min(300)),
        })
    }

    pub async fn wait_enrollment(&self, enrollment: Enrollment) -> Result<RelayAccount> {
        self.wait_enrollment_with(enrollment, |_| {}).await
    }

    pub async fn wait_enrollment_with(
        &self,
        enrollment: Enrollment,
        mut on_status: impl FnMut(EnrollmentStatus),
    ) -> Result<RelayAccount> {
        let Enrollment {
            login_id,
            interval,
            mut deadline,
            ..
        } = enrollment;
        let mut approval_hint: Option<String> = None;
        let mut approval = false;
        let mut delay = interval;
        let mut last_status: Option<EnrollmentStatus> = None;
        let mut announce = |status: EnrollmentStatus| {
            if last_status != Some(status) {
                last_status = Some(status);
                on_status(status);
            }
        };
        let result = loop {
            let poll = async {
                sleep(delay).await;
                self.post("/auth/app/login/poll", json!({"login_id": &login_id}), None)
                    .await
            };
            let reply = match tokio::time::timeout_at(deadline, poll).await {
                Ok(Ok(reply)) => reply,
                Ok(Err(error)) => {
                    return Err(match &approval_hint {
                        Some(hint) => anyhow!("{error:#}; {hint}"),
                        None => error,
                    });
                }
                Err(_) => {
                    return Err(match approval_hint {
                        Some(hint) => anyhow!("relay enrollment expired; {hint}"),
                        None => anyhow!("relay enrollment expired"),
                    });
                }
            };
            match reply["status"].as_str() {
                Some("authorization_pending") => {
                    delay = interval;
                    announce(EnrollmentStatus::WaitingBrowser);
                }
                Some("slow_down") => {
                    delay = slow_down_delay(delay, interval);
                    announce(EnrollmentStatus::WaitingBrowser);
                }
                Some("device_approval_required") => {
                    delay = interval;
                    announce(EnrollmentStatus::WaitingDevice);
                    if !approval {
                        approval = true;
                        approval_hint = Some(approve_device_hint(&self.key.kid()));
                        deadline = Instant::now() + Duration::from_secs(300);
                    }
                }
                _ => break reply,
            }
        };
        let identity = field(&result, "identity_token")?;
        let user_id = field(&result, "user_id")?;
        let _lock = self.lock().await?;
        let old: Option<RelayAccount> = read_private(&self.dir.join("account.json"))?;
        let channel_id = old
            .map(|a| a.channel_id)
            .unwrap_or_else(|| format!("{:032x}", rand::random::<u128>()));
        let account = RelayAccount {
            origin: self.origin.clone(),
            user_id,
            channel_id,
        };
        write_private(&self.dir.join("account.json"), &account, false)?;
        *self.account.lock().unwrap() = Some(account.clone());
        *self.identity.lock().unwrap() = Some((identity, now_secs() + 3600));
        self.invalidate();
        Ok(account)
    }

    pub async fn enroll(&self, on_code: impl Fn(&str, &str)) -> Result<RelayAccount> {
        let enrollment = self.start_enrollment().await?;
        on_code(&enrollment.user_code, &enrollment.verification_uri);
        self.wait_enrollment(enrollment).await
    }

    pub async fn remove_device(&self) -> Result<Value> {
        let response = self
            .post("/auth/app/device/remove", json!({}), None)
            .await?;
        ensure!(
            response["removed"].as_bool() == Some(true),
            "relay device removal was not confirmed"
        );
        Ok(response)
    }

    async fn issue(&self, user: &str) -> Result<Value> {
        let cached = self.identity.lock().unwrap().take();
        let identity = match cached {
            Some((token, expiry)) if expiry > now_secs() + 60 => token,
            _ => field(
                &self
                    .post("/auth/app/refresh", json!({}), Some(user))
                    .await?,
                "identity_token",
            )?,
        };
        self.post(
            "/auth/app/session/issue",
            json!({"identity_token":identity}),
            Some(user),
        )
        .await
    }

    async fn get_session(&self) -> Result<String> {
        let _lock = self.lock().await?;
        let account = self
            .account()
            .ok_or_else(|| anyhow!("relay login required"))?;
        let user = &account.user_id;
        let path = self.dir.join("session.json");
        if let Some(error) = *self.stopped.lock().unwrap() {
            return Err(error.into());
        }
        // A saved session that no longer parses (truncated or corrupt
        // write, schema drift) can never match, so treat it as absent
        // and issue a fresh session, overwriting it below. Without
        // this, one corrupt file blocks session acquisition forever.
        // Security failures (permissions, owner) still propagate.
        let saved = match read_private::<Option<Session>>(&path) {
            Ok(saved) => saved.flatten(),
            Err(error) if error.to_string() == "invalid relay state" => None,
            Err(error) => return Err(error),
        };
        let kid = self.key.kid();
        let now = now_secs();
        let invalid = self.invalid.swap(false, Ordering::AcqRel);
        let (response, rotated) = match saved.filter(|s| {
            s.origin == self.origin
                && s.user_id == *user
                && s.kid == kid
                && !s.session_token.is_empty()
                && !s.refresh_token.is_empty()
        }) {
            Some(session) => {
                match choose_session_action(now, session.expires_at, session.rotated_short, invalid)
                {
                    SessionAction::Use => {
                        *self.session_expires_at.lock().unwrap() = Some(session.expires_at);
                        return Ok(session.session_token);
                    }
                    SessionAction::Rotate => {
                        let rotated = self
                            .post(
                                "/auth/app/session/rotate",
                                json!({"refresh_token":session.refresh_token}),
                                Some(user),
                            )
                            .await;
                        match rotated {
                            Ok(value) => (value, true),
                            Err(err)
                                if matches!(
                                    err.downcast_ref::<RelayError>(),
                                    Some(RelayError("SCV_UNAUTHORIZED"))
                                ) =>
                            {
                                write_private(&path, &Value::Null, false)?;
                                (self.issue(user).await?, false)
                            }
                            Err(err) => return Err(err),
                        }
                    }
                    SessionAction::Issue => (self.issue(user).await?, false),
                }
            }
            None => (self.issue(user).await?, false),
        };
        let ttl = response["expires_in"]
            .as_u64()
            .filter(|t| (1..=900).contains(t))
            .ok_or_else(|| anyhow!("invalid relay session lifetime"))?;
        let session = Session {
            origin: self.origin.clone(),
            user_id: user.clone(),
            kid,
            session_token: field(&response, "session_token")?,
            refresh_token: field(&response, "refresh_token")?,
            expires_at: now_secs() + ttl,
            rotated_short: rotated && ttl <= ROTATION_MARGIN_SECS,
        };
        write_private(&path, &session, false)?;
        *self.session_expires_at.lock().unwrap() = Some(session.expires_at);
        Ok(session.session_token)
    }
}

pub trait SessionSource: Send + Sync + 'static {
    fn session_token(&self) -> impl Future<Output = Result<String>> + Send;
    fn session_expires_at(&self) -> Option<u64> {
        None
    }
    fn invalidate(&self);
}

impl SessionSource for RelayAuth {
    async fn session_token(&self) -> Result<String> {
        let result = self.get_session().await;
        if result.is_err() {
            self.invalidate();
        }
        result
    }

    fn session_expires_at(&self) -> Option<u64> {
        *self.session_expires_at.lock().unwrap()
    }

    fn invalidate(&self) {
        self.invalid.store(true, Ordering::Release);
    }
}

#[cfg(test)]
#[path = "auth_tests.rs"]
mod tests;
