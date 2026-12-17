use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv6Addr, ToSocketAddrs};
use std::path::Path;

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{FileStore, StoreError, atomic_write, sha256_hex, valid_assistant_id};

const ROUTINE_FILE: &str = "routine.json";
pub const ROUTINE_STATE_FILE: &str = "routine_state.json";
const MAX_URL_LEN: usize = 2048;
const MAX_KEY_LEN: usize = 4096;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutineConfig {
    pub url: String,
    pub key: String,
}

/// A routine config that passed the same key and URL validation as set_routine.
pub struct PreparedRoutine(RoutineConfig);

impl PreparedRoutine {
    pub fn new(url: &str, key: &str) -> Result<Self, StoreError> {
        validate_routine_key(key)?;
        validate_routine_url(url)?;
        Ok(Self(RoutineConfig {
            url: url.to_string(),
            key: key.to_string(),
        }))
    }

    pub fn url(&self) -> &str {
        &self.0.url
    }
}

impl fmt::Debug for RoutineConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RoutineConfig")
            .field("url", &self.url)
            .field("key", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRoutineUrl {
    pub url: String,
    pub host: String,
    pub port: u16,
    pub literal_ip: Option<IpAddr>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedRoutineUrl {
    pub url: String,
    pub host: String,
    pub port: u16,
    pub addresses: Vec<IpAddr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutineSendClaim {
    Allowed,
    Wait { remaining_ms: u64 },
    Disabled { status: u16 },
    ConfigChanged,
}

#[derive(Default, Serialize, Deserialize)]
struct RoutineStateEntry {
    #[serde(default)]
    last_sent_ms: Option<u64>,
    #[serde(default)]
    disabled: Option<RoutineDisabled>,
}

#[derive(Serialize, Deserialize)]
struct RoutineDisabled {
    fingerprint: String,
    status: u16,
}

fn routine_fingerprint(config: &RoutineConfig) -> String {
    let mut bytes = Vec::with_capacity(config.url.len() + 1 + config.key.len());
    bytes.extend_from_slice(config.url.as_bytes());
    bytes.push(0);
    bytes.extend_from_slice(config.key.as_bytes());
    sha256_hex(&bytes)
}

fn bad_url(reason: &str) -> StoreError {
    StoreError::Invalid(format!("bad_webhook_url: {reason}"))
}

fn parse_port(raw: &str) -> Result<u16, StoreError> {
    if raw.is_empty() {
        return Ok(443);
    }
    if !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad_url("Callback must use public HTTPS"));
    }
    let port = raw
        .parse::<u16>()
        .map_err(|_| bad_url("Callback must use public HTTPS"))?;
    if port == 0 {
        return Err(bad_url("Callback must use public HTTPS"));
    }
    Ok(port)
}

pub fn parse_routine_url(raw: &str) -> Result<ParsedRoutineUrl, StoreError> {
    if raw.chars().count() > MAX_URL_LEN
        || raw.chars().any(|c| {
            c == '#' || c == '\\' || c.is_whitespace() || matches!(c, '\u{0}'..='\u{1f}' | '\u{7f}')
        })
    {
        return Err(bad_url("Callback must use public HTTPS"));
    }
    let Some((scheme, rest)) = raw.split_once("://") else {
        return Err(bad_url("Callback must use public HTTPS"));
    };
    if !scheme.eq_ignore_ascii_case("https") {
        return Err(bad_url("Callback must use public HTTPS"));
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('@') {
        return Err(bad_url("Callback must use public HTTPS"));
    }
    let (host, literal_ip, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some(close) = after_bracket.find(']') else {
            return Err(bad_url("Callback must use public HTTPS"));
        };
        let host = &after_bracket[..close];
        let remainder = &after_bracket[close + 1..];
        let port = if remainder.is_empty() {
            443
        } else if let Some(port) = remainder.strip_prefix(':') {
            parse_port(port)?
        } else {
            return Err(bad_url("Callback must use public HTTPS"));
        };
        let ip = host
            .parse::<Ipv6Addr>()
            .map_err(|_| bad_url("Callback must use public HTTPS"))?;
        (host.to_ascii_lowercase(), Some(IpAddr::V6(ip)), port)
    } else {
        let (host, port) = if let Some((host, port)) = authority.split_once(':') {
            if port.contains(':') {
                return Err(bad_url("Callback must use public HTTPS"));
            }
            (host, parse_port(port)?)
        } else {
            (authority, 443)
        };
        if host.is_empty()
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        {
            return Err(bad_url("Callback must use public HTTPS"));
        }
        let host = host.to_ascii_lowercase();
        let literal_ip = host.parse::<IpAddr>().ok();
        (host, literal_ip, port)
    };
    Ok(ParsedRoutineUrl {
        url: raw.to_string(),
        host,
        port,
        literal_ip,
    })
}

pub fn routine_host_allowed_with(host: &str, allowlist: Option<&str>) -> bool {
    let host = host.to_ascii_lowercase();
    host == "api2.cursor.sh"
        || host == "grok.com"
        || host.ends_with(".grok.com")
        || host == "x.ai"
        || host.ends_with(".x.ai")
        || allowlist.is_some_and(|list| {
            list.split(',')
                .any(|item| item.trim().to_ascii_lowercase() == host)
        })
}

pub fn routine_host_allowed(host: &str) -> bool {
    let allowlist = std::env::var("SCV_CALL_ROUTINE_HOST_ALLOWLIST").ok();
    routine_host_allowed_with(host, allowlist.as_deref())
}

pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let octets = ip.octets();
            !matches!(
                octets,
                [0, ..]
                    | [10, ..]
                    | [100, 64..=127, ..]
                    | [127, ..]
                    | [169, 254, ..]
                    | [172, 16..=31, ..]
                    | [192, 0, 0 | 2, _]
                    | [192, 88, 99, _]
                    | [192, 168, ..]
                    | [198, 18 | 19, ..]
                    | [198, 51, 100, _]
                    | [203, 0, 113, _]
                    | [168, 63, 129, 16]
                    | [224..=255, ..]
            )
        }
        IpAddr::V6(ip) => {
            let [first, second, ..] = ip.segments();
            (0x2000..=0x3fff).contains(&first)
                && !matches!(
                    (first, second),
                    (0x2001, 0..=0x01ff | 0x0db8) | (0x2002, _) | (0x3fff, 0..=0x0fff)
                )
        }
    }
}

pub fn validate_routine_addresses(addresses: &[IpAddr]) -> Result<(), StoreError> {
    if addresses.is_empty() || addresses.iter().any(|ip| !is_public_ip(*ip)) {
        return Err(bad_url("Callback must use public HTTPS"));
    }
    Ok(())
}

pub fn validate_routine_url_with<F>(raw: &str, lookup: F) -> Result<ValidatedRoutineUrl, StoreError>
where
    F: FnOnce(&str, u16) -> Result<Vec<IpAddr>, String>,
{
    let parsed = parse_routine_url(raw)?;
    if !routine_host_allowed(&parsed.host) {
        return Err(bad_url("Routine host is not allowed"));
    }
    let addresses = if let Some(ip) = parsed.literal_ip {
        vec![ip]
    } else {
        lookup(&parsed.host, parsed.port).map_err(|_| bad_url("Callback must use public HTTPS"))?
    };
    validate_routine_addresses(&addresses)?;
    Ok(ValidatedRoutineUrl {
        url: parsed.url,
        host: parsed.host,
        port: parsed.port,
        addresses,
    })
}

pub fn validate_routine_url(raw: &str) -> Result<ValidatedRoutineUrl, StoreError> {
    validate_routine_url_with(raw, |host, port| {
        (host, port)
            .to_socket_addrs()
            .map(|addresses| addresses.map(|address| address.ip()).collect())
            .map_err(|err| err.to_string())
    })
}

pub fn validate_routine_key(key: &str) -> Result<(), StoreError> {
    if key.is_empty() || key.chars().count() > MAX_KEY_LEN || key.chars().any(|c| c.is_control()) {
        return Err(StoreError::Invalid("invalid routine key".into()));
    }
    Ok(())
}

fn owner_matches(file: &fs::Metadata, parent: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        file.uid() == parent.uid()
    }
    #[cfg(not(unix))]
    {
        let _ = (file, parent);
        true
    }
}

fn private_file_ok(meta: &fs::Metadata) -> bool {
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o077 == 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub(crate) fn read_private<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, StoreError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    if !private_file_ok(&meta) {
        return Err(StoreError::Corrupt("insecure routine file".into()));
    }
    let parent = path
        .parent()
        .ok_or_else(|| StoreError::Corrupt("routine file has no parent".into()))?;
    let parent_meta = fs::symlink_metadata(parent)?;
    if !owner_matches(&meta, &parent_meta) {
        return Err(StoreError::Corrupt("insecure routine file owner".into()));
    }
    let bytes = fs::read(path)?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| StoreError::Corrupt(format!("invalid routine state: {}", path.display())))
}

pub(crate) fn write_private(path: &Path, value: &impl Serialize) -> Result<(), StoreError> {
    let bytes = serde_json::to_vec(value)
        .map_err(|err| StoreError::Corrupt(format!("routine config: {err}")))?;
    atomic_write(path, &bytes)?;
    if let Some(parent) = path.parent() {
        #[cfg(unix)]
        {
            fs::File::open(parent)?.sync_all()?;
        }
        #[cfg(not(unix))]
        let _ = parent;
    }
    Ok(())
}

impl FileStore {
    pub fn set_routine(&self, assistant_id: &str, url: &str, key: &str) -> Result<(), StoreError> {
        if !valid_assistant_id(assistant_id) {
            return Err(StoreError::Invalid(format!(
                "invalid assistant id: {assistant_id}"
            )));
        }
        self.set_prepared_routine(assistant_id, PreparedRoutine::new(url, key)?)
    }

    pub fn set_prepared_routine(
        &self,
        assistant_id: &str,
        routine: PreparedRoutine,
    ) -> Result<(), StoreError> {
        if !valid_assistant_id(assistant_id) {
            return Err(StoreError::Invalid(format!(
                "invalid assistant id: {assistant_id}"
            )));
        }
        let _guard = self.acquire_lock()?;
        let path = self.state_dir().join(ROUTINE_FILE);
        let mut routines: BTreeMap<String, RoutineConfig> =
            read_private(&path)?.unwrap_or_default();
        let state_path = self.state_dir().join(ROUTINE_STATE_FILE);
        let mut states: BTreeMap<String, RoutineStateEntry> =
            read_private(&state_path)?.unwrap_or_default();
        let state_changed = states.remove(assistant_id).is_some();
        routines.insert(assistant_id.to_string(), routine.0);
        write_private(&path, &routines)?;
        if state_changed {
            write_private(&state_path, &states)?;
        }
        Ok(())
    }

    pub fn clear_routine(&self, assistant_id: &str) -> Result<bool, StoreError> {
        if !valid_assistant_id(assistant_id) {
            return Err(StoreError::Invalid(format!(
                "invalid assistant id: {assistant_id}"
            )));
        }
        let _guard = self.acquire_lock()?;
        let path = self.state_dir().join(ROUTINE_FILE);
        let state_path = self.state_dir().join(ROUTINE_STATE_FILE);
        let mut states: BTreeMap<String, RoutineStateEntry> =
            read_private(&state_path)?.unwrap_or_default();
        let state_removed = states.remove(assistant_id).is_some();
        let Some(mut routines) = read_private::<BTreeMap<String, RoutineConfig>>(&path)? else {
            if state_removed {
                write_private(&state_path, &states)?;
            }
            return Ok(false);
        };
        let removed = routines.remove(assistant_id).is_some();
        if removed {
            write_private(&path, &routines)?;
        }
        if state_removed {
            write_private(&state_path, &states)?;
        }
        Ok(removed)
    }

    pub fn get_routine(&self, assistant_id: &str) -> Result<Option<RoutineConfig>, StoreError> {
        if !valid_assistant_id(assistant_id) {
            return Err(StoreError::Invalid(format!(
                "invalid assistant id: {assistant_id}"
            )));
        }
        let _guard = self.acquire_lock()?;
        let path = self.state_dir().join(ROUTINE_FILE);
        Ok(read_private::<BTreeMap<String, RoutineConfig>>(&path)?
            .and_then(|mut routines| routines.remove(assistant_id)))
    }

    pub fn routine_disabled_status(
        &self,
        assistant_id: &str,
        config: &RoutineConfig,
    ) -> Result<Option<u16>, StoreError> {
        if !valid_assistant_id(assistant_id) {
            return Err(StoreError::Invalid(format!(
                "invalid assistant id: {assistant_id}"
            )));
        }
        let _guard = self.acquire_lock()?;
        let path = self.state_dir().join(ROUTINE_STATE_FILE);
        let states = read_private::<BTreeMap<String, RoutineStateEntry>>(&path)?;
        let fingerprint = routine_fingerprint(config);
        Ok(states
            .and_then(|mut states| states.remove(assistant_id))
            .and_then(|entry| entry.disabled)
            .filter(|disabled| disabled.fingerprint == fingerprint)
            .map(|disabled| disabled.status))
    }

    pub fn claim_routine_send(
        &self,
        assistant_id: &str,
        config: &RoutineConfig,
        now_ms: u64,
        interval_ms: u64,
    ) -> Result<RoutineSendClaim, StoreError> {
        if !valid_assistant_id(assistant_id) {
            return Err(StoreError::Invalid(format!(
                "invalid assistant id: {assistant_id}"
            )));
        }
        let _guard = self.acquire_lock()?;
        let routines =
            read_private::<BTreeMap<String, RoutineConfig>>(&self.state_dir().join(ROUTINE_FILE))?;
        if routines
            .as_ref()
            .and_then(|routines| routines.get(assistant_id))
            != Some(config)
        {
            return Ok(RoutineSendClaim::ConfigChanged);
        }
        let fingerprint = routine_fingerprint(config);
        let path = self.state_dir().join(ROUTINE_STATE_FILE);
        let mut states: BTreeMap<String, RoutineStateEntry> =
            read_private(&path)?.unwrap_or_default();
        let entry = states.entry(assistant_id.to_string()).or_default();
        if let Some(disabled) = &entry.disabled {
            if disabled.fingerprint == fingerprint {
                return Ok(RoutineSendClaim::Disabled {
                    status: disabled.status,
                });
            }
            entry.disabled = None;
        }
        if let Some(last) = entry.last_sent_ms {
            let mut reset_clock = false;
            let last = if last > now_ms {
                entry.last_sent_ms = Some(now_ms);
                reset_clock = true;
                now_ms
            } else {
                last
            };
            let due = last.saturating_add(interval_ms);
            if due > now_ms {
                if reset_clock {
                    write_private(&path, &states)?;
                }
                return Ok(RoutineSendClaim::Wait {
                    remaining_ms: (due - now_ms).min(interval_ms),
                });
            }
        }
        entry.last_sent_ms = Some(now_ms);
        write_private(&path, &states)?;
        Ok(RoutineSendClaim::Allowed)
    }

    pub fn disable_routine(
        &self,
        assistant_id: &str,
        config: &RoutineConfig,
        status: u16,
    ) -> Result<(), StoreError> {
        if !valid_assistant_id(assistant_id) {
            return Err(StoreError::Invalid(format!(
                "invalid assistant id: {assistant_id}"
            )));
        }
        let _guard = self.acquire_lock()?;
        // A send that was in flight while the owner replaced or cleared
        // the configuration must not disable (or resurrect state for)
        // whatever is configured now, nor overwrite a newer config's
        // disabled entry. Mirrors the ConfigChanged check in
        // claim_routine_send.
        let routines =
            read_private::<BTreeMap<String, RoutineConfig>>(&self.state_dir().join(ROUTINE_FILE))?;
        if routines
            .as_ref()
            .and_then(|routines| routines.get(assistant_id))
            != Some(config)
        {
            return Ok(());
        }
        let path = self.state_dir().join(ROUTINE_STATE_FILE);
        let mut states: BTreeMap<String, RoutineStateEntry> =
            read_private(&path)?.unwrap_or_default();
        let entry = states.entry(assistant_id.to_string()).or_default();
        entry.disabled = Some(RoutineDisabled {
            fingerprint: routine_fingerprint(config),
            status,
        });
        write_private(&path, &states)
    }
}

#[cfg(test)]
#[path = "routine_url_tests.rs"]
mod tests;
