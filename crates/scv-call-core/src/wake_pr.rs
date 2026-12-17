use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs::{self, File},
    path::PathBuf,
};

use serde::{Deserialize, Serialize};

use crate::{
    FileStore, StoreError, open_private_lock_file,
    routine::{read_private, write_private},
    valid_assistant_id,
};

const CONFIG: &str = "wake_pr.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakePr {
    repo: String,
    number: u64,
}

impl WakePr {
    pub fn parse(value: &str) -> Result<Self, StoreError> {
        let invalid =
            || StoreError::Invalid("wake PR must be owner/repo#N (positive PR number)".into());
        let (repo, number) = value.split_once('#').ok_or_else(invalid)?;
        let (owner, name) = repo.split_once('/').ok_or_else(invalid)?;
        let valid_name = |s: &str| {
            !s.is_empty()
                && s.len() <= 100
                && s != "."
                && s != ".."
                && !s.starts_with('-')
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        };
        if owner.is_empty()
            || owner.len() > 39
            || !owner.as_bytes()[0].is_ascii_alphanumeric()
            || !owner.as_bytes()[owner.len() - 1].is_ascii_alphanumeric()
            || !owner
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || !valid_name(name)
            || !number
                .as_bytes()
                .first()
                .is_some_and(|b| matches!(b, b'1'..=b'9'))
            || !number.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(invalid());
        }
        Ok(Self {
            repo: repo.into(),
            number: number.parse().map_err(|_| invalid())?,
        })
    }
    pub fn repo(&self) -> &str {
        &self.repo
    }
    pub fn number(&self) -> u64 {
        self.number
    }
}

impl std::fmt::Display for WakePr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}#{}", self.repo, self.number)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakePrConfig {
    target: WakePr,
    gh: PathBuf,
}

impl WakePrConfig {
    pub fn prepare(value: &str) -> Result<Self, StoreError> {
        let target = WakePr::parse(value)?;
        Self::from_path(target, std::env::var_os("PATH").as_deref())
    }
    fn from_path(target: WakePr, path: Option<&OsStr>) -> Result<Self, StoreError> {
        #[cfg(windows)]
        let binary = "gh.exe";
        #[cfg(not(windows))]
        let binary = "gh";
        let gh = path
            .into_iter()
            .flat_map(std::env::split_paths)
            // Never pin a relative PATH entry to a task checkout.
            .filter(|p| p.is_absolute())
            .map(|p| p.join(binary))
            .find(|p| {
                let Ok(meta) = fs::metadata(p) else {
                    return false;
                };
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    meta.is_file() && meta.permissions().mode() & 0o111 != 0
                }
                #[cfg(not(unix))]
                meta.is_file()
            })
            .ok_or_else(|| {
                StoreError::Invalid(
                    "gh not found on PATH; install GitHub CLI and rerun wake-pr set".into(),
                )
            })?;
        Ok(Self { target, gh })
    }
    pub fn target(&self) -> &WakePr {
        &self.target
    }
    pub fn gh(&self) -> &std::path::Path {
        &self.gh
    }

    fn validate(&self) -> Result<(), StoreError> {
        WakePr::parse(&self.target.to_string())?;
        if !self.gh.is_absolute() {
            return Err(StoreError::Corrupt(
                "wake PR gh path must be absolute".into(),
            ));
        }
        Ok(())
    }
}

fn checked_id(id: &str) -> Result<(), StoreError> {
    if valid_assistant_id(id) {
        Ok(())
    } else {
        Err(StoreError::Invalid("invalid assistant id".into()))
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct WakePrDeliveryState {
    #[serde(default)]
    pub target: Option<String>,
    pub last_attempt_ms: Option<u64>,
    // Last successful batch, so competing senders don't repeat the same work.
    pub delivered: Vec<String>,
}

pub struct WakePrDeliveryLock {
    _file: File,
    path: PathBuf,
}

impl WakePrDeliveryLock {
    pub fn read(&self) -> Result<WakePrDeliveryState, StoreError> {
        Ok(read_private(&self.path)?.unwrap_or_default())
    }
    pub fn write(&self, state: &WakePrDeliveryState) -> Result<(), StoreError> {
        write_private(&self.path, state)
    }
}

impl FileStore {
    pub fn set_wake_pr(&self, id: &str, config: WakePrConfig) -> Result<(), StoreError> {
        checked_id(id)?;
        config.validate()?;
        let _guard = self.acquire_lock()?;
        let path = self.state_dir().join(CONFIG);
        let mut configs: BTreeMap<String, WakePrConfig> = read_private(&path)?.unwrap_or_default();
        configs.insert(id.into(), config);
        write_private(&path, &configs)
    }

    pub fn get_wake_pr(&self, id: &str) -> Result<Option<WakePrConfig>, StoreError> {
        checked_id(id)?;
        let _guard = self.acquire_lock()?;
        let config =
            read_private::<BTreeMap<String, WakePrConfig>>(&self.state_dir().join(CONFIG))?
                .and_then(|mut configs| configs.remove(id));
        if let Some(config) = &config {
            config.validate()?;
        }
        Ok(config)
    }

    pub fn clear_wake_pr(&self, id: &str) -> Result<bool, StoreError> {
        checked_id(id)?;
        let _guard = self.acquire_lock()?;
        let path = self.state_dir().join(CONFIG);
        let mut configs: BTreeMap<String, WakePrConfig> = read_private(&path)?.unwrap_or_default();
        let removed = configs.remove(id).is_some();
        if removed {
            write_private(&path, &configs)?;
        }
        Ok(removed)
    }

    /// The caller holds this private lock across the send, not the store-wide lock.
    pub fn try_wake_pr_delivery(&self, id: &str) -> Result<Option<WakePrDeliveryLock>, StoreError> {
        checked_id(id)?;
        let dir = self.state_dir();
        let file = open_private_lock_file(&dir.join(format!("wake-pr-{id}.lock")))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(WakePrDeliveryLock {
                _file: file,
                path: dir.join(format!("wake-pr-{id}.json")),
            })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }
}

#[cfg(all(test, unix))]
#[path = "wake_pr_tests.rs"]
mod tests;
