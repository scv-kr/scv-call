use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::now_unix;

pub(crate) const MAX_CLIENTS: usize = 256;
// Short on purpose: a flood of unauthenticated registrations can hold the
// table full only this long before its oldest unused entries are reclaimed.
const UNUSED_CLIENT_TTL_SECS: u64 = 600;

pub(crate) const OAUTH_FILE: &str = "oauth.json";
pub(crate) const CLIENT_SECRETS_FILE: &str = "oauth_client_secrets.json";
pub(crate) const LOCK_FILE: &str = "oauth.lock";
pub(crate) const OAUTH_DATA_VERSION: u32 = 1;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct OAuthData {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub clients: BTreeMap<String, ClientRecord>,
    #[serde(default)]
    pub codes: BTreeMap<String, CodeRecord>,
    #[serde(default)]
    pub access_tokens: BTreeMap<String, AccessTokenRecord>,
    #[serde(default)]
    pub refresh_tokens: BTreeMap<String, RefreshTokenRecord>,
    // Consent CSRF tokens used to be persisted here; they are memory-only
    // now. A legacy `csrf` field is ignored on load and dropped on the
    // next rewrite.
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ClientRecord {
    pub client_id: String,
    pub client_name: String,
    pub redirect_uris: Vec<String>,
    pub grant_types: Vec<String>,
    pub response_types: Vec<String>,
    pub token_endpoint_auth_method: String,
    // Legacy d4780a0 records carried the hash inline. New hashes live in
    // oauth_client_secrets.json so an older binary rewriting oauth.json keeps them.
    #[serde(default, skip_serializing)]
    pub client_secret_hash: Option<String>,
    pub issued_at: u64,
    #[serde(default = "protect_legacy_client")]
    pub ever_issued_tokens: bool,
}

fn protect_legacy_client() -> bool {
    true
}

impl OAuthData {
    pub(crate) fn reserve_client_slot(&mut self, now: u64) -> bool {
        if self.clients.len() < MAX_CLIENTS {
            return true;
        }
        let needed = self.clients.len() - MAX_CLIENTS + 1;
        let pending: std::collections::BTreeSet<_> = self
            .codes
            .values()
            .filter(|code| code.expires_at > now)
            .map(|code| code.client_id.as_str())
            .collect();
        let mut candidates: Vec<_> = self
            .clients
            .iter()
            .filter(|(id, client)| {
                !client.ever_issued_tokens
                    && now.saturating_sub(client.issued_at) >= UNUSED_CLIENT_TTL_SECS
                    && !pending.contains(id.as_str())
            })
            .map(|(id, client)| (client.issued_at, id.clone()))
            .collect();
        if candidates.len() < needed {
            return false;
        }
        candidates.sort_unstable();
        for (_, id) in candidates.into_iter().take(needed) {
            self.clients.remove(&id);
        }
        true
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CodeRecord {
    pub assistant: String,
    #[serde(default)]
    pub secret_generation: u64,
    pub client_id: String,
    pub redirect_uri: String,
    pub code_challenge: String,
    pub scope: String,
    pub resource: String,
    pub expires_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AccessTokenRecord {
    pub assistant: String,
    #[serde(default)]
    pub secret_generation: u64,
    pub client_id: String,
    pub scope: String,
    pub family: String,
    pub resource: String,
    pub expires_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RefreshTokenRecord {
    pub assistant: String,
    #[serde(default)]
    pub secret_generation: u64,
    pub client_id: String,
    pub scope: String,
    pub family: String,
    pub resource: String,
    pub expires_at: u64,
    #[serde(default)]
    pub used: bool,
}

pub(crate) struct OAuthFile {
    path: PathBuf,
    secrets_path: PathBuf,
    lock_path: PathBuf,
    process: Mutex<()>,
}

impl OAuthFile {
    pub(crate) fn open(state_dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(state_dir)?;
        let store = Self {
            path: state_dir.join(OAUTH_FILE),
            secrets_path: state_dir.join(CLIENT_SECRETS_FILE),
            lock_path: state_dir.join(LOCK_FILE),
            process: Mutex::new(()),
        };
        let lock_file = store.open_lock()?;
        if store.path.exists() {
            fs::set_permissions(&store.path, fs::Permissions::from_mode(0o600))?;
        } else {
            let data = OAuthData {
                version: OAUTH_DATA_VERSION,
                ..OAuthData::default()
            };
            write_data(&store.path, &data)?;
        }
        if store.secrets_path.exists() {
            fs::set_permissions(&store.secrets_path, fs::Permissions::from_mode(0o600))?;
        }
        drop(lock_file);
        Ok(store)
    }

    fn open_lock(&self) -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&self.lock_path)?;
        fs::set_permissions(&self.lock_path, fs::Permissions::from_mode(0o600))?;
        file.lock()?;
        Ok(file)
    }

    pub(crate) fn read<R>(&self, f: impl FnOnce(&OAuthData) -> io::Result<R>) -> io::Result<R> {
        let _process = self
            .process
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let lock_file = self.open_lock()?;
        let data = self.load()?;
        let out = f(&data);
        drop(lock_file);
        out
    }

    pub(crate) fn update<R>(
        &self,
        f: impl FnOnce(&mut OAuthData) -> io::Result<R>,
    ) -> io::Result<R> {
        self.try_update(f)
    }

    pub(crate) fn try_update<R, E: From<io::Error>>(
        &self,
        f: impl FnOnce(&mut OAuthData) -> Result<R, E>,
    ) -> Result<R, E> {
        let _process = self
            .process
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let lock_file = self.open_lock()?;
        let mut data = self.load()?;
        let out = f(&mut data)?;
        // Stamp the current version: a legacy or empty file otherwise
        // keeps version 0 forever, defeating the newer-version guard.
        data.version = OAUTH_DATA_VERSION;
        prune(&mut data, now_unix());
        let secrets = collect_secrets(&data);
        write_secrets(&self.secrets_path, &secrets)?;
        write_data(&self.path, &data)?;
        drop(lock_file);
        Ok(out)
    }

    fn load(&self) -> io::Result<OAuthData> {
        let mut data = read_data(&self.path)?;
        check_supported_version(&data)?;
        let secrets = read_secrets(&self.secrets_path)?;
        for (client_id, client) in data.clients.iter_mut() {
            if let Some(hash) = secrets.get(client_id) {
                client.client_secret_hash = Some(hash.clone());
            }
        }
        Ok(data)
    }
}

fn check_supported_version(data: &OAuthData) -> io::Result<()> {
    if data.version > OAUTH_DATA_VERSION {
        let message = format!(
            "oauth state version {} is newer than supported version {}; refusing to load or rewrite it",
            data.version, OAUTH_DATA_VERSION
        );
        eprintln!("scv-call-oauth: {message}");
        return Err(io::Error::new(io::ErrorKind::InvalidData, message));
    }
    Ok(())
}

fn read_data(path: &Path) -> io::Result<OAuthData> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(OAuthData::default()),
        Err(error) => return Err(error),
    };
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    if text.trim().is_empty() {
        return Ok(OAuthData::default());
    }
    serde_json::from_str(&text).map_err(|error| {
        io::Error::new(io::ErrorKind::InvalidData, format!("oauth state: {error}"))
    })
}

fn read_secrets(path: &Path) -> io::Result<BTreeMap<String, String>> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error),
    };
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    if text.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    serde_json::from_str(&text).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("oauth client secrets: {error}"),
        )
    })
}

fn collect_secrets(data: &OAuthData) -> BTreeMap<String, String> {
    data.clients
        .iter()
        .filter_map(|(client_id, client)| {
            client
                .client_secret_hash
                .as_ref()
                .map(|hash| (client_id.clone(), hash.clone()))
        })
        .collect()
}

fn write_data(path: &Path, data: &OAuthData) -> io::Result<()> {
    write_json_atomic(path, OAUTH_FILE, data)
}

fn write_secrets(path: &Path, secrets: &BTreeMap<String, String>) -> io::Result<()> {
    write_json_atomic(path, CLIENT_SECRETS_FILE, secrets)
}

fn write_json_atomic<T: Serialize>(path: &Path, stem: &str, value: &T) -> io::Result<()> {
    let dir = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "oauth state path has no parent",
        )
    })?;
    let mut bytes = serde_json::to_vec_pretty(value)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    bytes.push(b'\n');
    let counter = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{stem}.tmp-{}-{}", std::process::id(), counter));
    let result = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, path)?;
        // Make the rename itself durable, not just the file contents.
        File::open(dir)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn prune(data: &mut OAuthData, now: u64) {
    data.codes.retain(|_, record| record.expires_at > now);
    data.access_tokens
        .retain(|_, record| record.expires_at > now);
    data.refresh_tokens
        .retain(|_, record| record.expires_at > now);
}
