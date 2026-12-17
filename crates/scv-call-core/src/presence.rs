use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::{
    AssistantId, FileStore, StoreError, now_rfc3339, random_hex, read_checks_unlocked, sha256_hex,
    write_checks_unlocked,
};

pub const DEFAULT_CHECK_INTERVAL_SECS: u64 = 30;
pub const DEFAULT_REWAKE_SECS: u64 = 120;
pub const PRESENCE_BINDING_HEX_LEN: usize = 48;

fn default_check_interval_secs() -> u64 {
    DEFAULT_CHECK_INTERVAL_SECS
}

fn default_rewake_secs() -> u64 {
    DEFAULT_REWAKE_SECS
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresenceConfig {
    #[serde(default = "default_check_interval_secs")]
    pub check_interval_secs: u64,
    #[serde(default = "default_rewake_secs")]
    pub rewake_secs: u64,
}

impl Default for PresenceConfig {
    fn default() -> Self {
        Self {
            check_interval_secs: DEFAULT_CHECK_INTERVAL_SECS,
            rewake_secs: DEFAULT_REWAKE_SECS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresenceBinding {
    pub id: String,
    pub assistant: AssistantId,
    pub created_at: String,
    #[serde(default)]
    pub secret_generation: u64,
    #[serde(default)]
    pub revoked: bool,
    #[serde(default)]
    pub revoked_at: Option<String>,
    #[serde(default)]
    pub config: PresenceConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresenceSignal {
    pub pending: bool,
    pub cursor: String,
}

type PresenceMap = BTreeMap<String, PresenceBinding>;

pub fn valid_binding_id(id: &str) -> bool {
    id.len() == PRESENCE_BINDING_HEX_LEN
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn validate_config(config: PresenceConfig) -> Result<PresenceConfig, StoreError> {
    if !(10..=600).contains(&config.check_interval_secs) {
        return Err(StoreError::Invalid(
            "check_interval_secs must be between 10 and 600".into(),
        ));
    }
    if !(15..=3600).contains(&config.rewake_secs) {
        return Err(StoreError::Invalid(
            "rewake_secs must be between 15 and 3600".into(),
        ));
    }
    Ok(config)
}

impl FileStore {
    fn presence_path(&self) -> PathBuf {
        self.state_dir.join("presence.json")
    }

    pub fn get_presence_binding(
        &self,
        binding_id: &str,
    ) -> Result<Option<PresenceBinding>, StoreError> {
        if !valid_binding_id(binding_id) {
            return Ok(None);
        }
        let _guard = self.acquire_lock()?;
        let bindings: PresenceMap = read_checks_unlocked(&self.presence_path())?;
        Ok(bindings.get(binding_id).cloned())
    }

    pub fn active_presence_binding(
        &self,
        assistant: &str,
    ) -> Result<Option<PresenceBinding>, StoreError> {
        let _guard = self.acquire_lock()?;
        let assistants = self.read_assistants_unlocked()?;
        let Some(record) = assistants.get(assistant) else {
            return Ok(None);
        };
        if record.wake != crate::WakeMode::PresenceHook {
            return Ok(None);
        }
        let bindings: PresenceMap = read_checks_unlocked(&self.presence_path())?;
        Ok(bindings.into_values().find(|binding| {
            binding.assistant == assistant
                && !binding.revoked
                && binding.secret_generation == record.secret_generation
        }))
    }

    pub fn ensure_presence_binding(&self, assistant: &str) -> Result<PresenceBinding, StoreError> {
        let _guard = self.acquire_lock()?;
        let assistants = self.read_assistants_unlocked()?;
        let record = assistants
            .get(assistant)
            .ok_or_else(|| StoreError::UnknownAssistant(assistant.to_string()))?;
        let secret_generation = record.secret_generation;
        let path = self.presence_path();
        let mut bindings: PresenceMap = read_checks_unlocked(&path)?;
        if let Some(existing) = bindings
            .values()
            .find(|binding| {
                binding.assistant == assistant
                    && !binding.revoked
                    && binding.secret_generation == secret_generation
            })
            .cloned()
        {
            return Ok(existing);
        }
        // Inherit the previous binding's intervals: re-registering
        // revokes it, and silently resetting a tuned check/rewake
        // interval to defaults would change hook behaviour unasked.
        let config = validate_config(inherited_config(&bindings, assistant)).unwrap_or_default();
        let binding = insert_new_binding(&mut bindings, assistant, secret_generation, config);
        write_checks_unlocked(&path, &bindings)?;
        Ok(binding)
    }

    pub fn reissue_presence_binding(
        &self,
        assistant: &str,
        config: Option<PresenceConfig>,
    ) -> Result<PresenceBinding, StoreError> {
        let _guard = self.acquire_lock()?;
        let assistants = self.read_assistants_unlocked()?;
        let record = assistants
            .get(assistant)
            .ok_or_else(|| StoreError::UnknownAssistant(assistant.to_string()))?;
        let secret_generation = record.secret_generation;
        let path = self.presence_path();
        let mut bindings: PresenceMap = read_checks_unlocked(&path)?;
        let inherited = inherited_config(&bindings, assistant);
        let cfg = validate_config(config.unwrap_or(inherited))?;
        let now = now_rfc3339();
        for binding in bindings.values_mut() {
            if binding.assistant == assistant && !binding.revoked {
                binding.revoked = true;
                binding.revoked_at = Some(now.clone());
            }
        }
        let binding = insert_new_binding(&mut bindings, assistant, secret_generation, cfg);
        write_checks_unlocked(&path, &bindings)?;
        Ok(binding)
    }

    pub fn revoke_presence_bindings(&self, assistant: &str) -> Result<usize, StoreError> {
        let _guard = self.acquire_lock()?;
        self.revoke_presence_bindings_unlocked(assistant)
    }

    pub(crate) fn revoke_presence_bindings_unlocked(
        &self,
        assistant: &str,
    ) -> Result<usize, StoreError> {
        let path = self.presence_path();
        let mut bindings: PresenceMap = read_checks_unlocked(&path)?;
        let now = now_rfc3339();
        let mut revoked = 0;
        for binding in bindings.values_mut() {
            if binding.assistant == assistant && !binding.revoked {
                binding.revoked = true;
                binding.revoked_at = Some(now.clone());
                revoked += 1;
            }
        }
        if revoked > 0 {
            write_checks_unlocked(&path, &bindings)?;
        }
        Ok(revoked)
    }

    pub fn revoke_presence_binding(&self, binding_id: &str) -> Result<bool, StoreError> {
        if !valid_binding_id(binding_id) {
            return Ok(false);
        }
        let _guard = self.acquire_lock()?;
        let path = self.presence_path();
        let mut bindings: PresenceMap = read_checks_unlocked(&path)?;
        let Some(binding) = bindings.get_mut(binding_id) else {
            return Ok(false);
        };
        if binding.revoked {
            return Ok(false);
        }
        binding.revoked = true;
        binding.revoked_at = Some(now_rfc3339());
        write_checks_unlocked(&path, &bindings)?;
        Ok(true)
    }

    pub fn presence_signal(&self, binding: &PresenceBinding) -> Result<PresenceSignal, StoreError> {
        let _guard = self.acquire_lock()?;
        let tasks = self.read_all_tasks_unlocked()?;
        let mut pending_ids: Vec<_> = tasks
            .into_iter()
            .filter(|task| task.assistant == binding.assistant && !task.state.is_terminal())
            .map(|task| {
                let update = if task.state == crate::TaskState::Accepted {
                    crate::collab::unread_owner_seq(&task)
                } else {
                    None
                };
                // A resumed task keeps the same ID, but is new work.
                (task.id, task.epoch, update)
            })
            .collect();
        pending_ids.sort();
        let pending = !pending_ids.is_empty();
        let payload = serde_json::to_vec(&(&binding.id, &binding.created_at, &pending_ids))
            .map_err(|err| StoreError::Corrupt(format!("presence cursor: {err}")))?;
        let cursor = sha256_hex(&payload);
        Ok(PresenceSignal { pending, cursor })
    }
}

/// The assistant's most recent binding config, revoked or not: secret
/// rotation revokes the old binding, but its intervals are still the
/// owner's last setting. Highest secret generation wins, then latest
/// creation; binding ids only break exact ties deterministically.
fn inherited_config(bindings: &PresenceMap, assistant: &str) -> PresenceConfig {
    bindings
        .values()
        .filter(|binding| binding.assistant == assistant)
        .max_by(|left, right| {
            left.secret_generation
                .cmp(&right.secret_generation)
                .then_with(|| left.created_at.cmp(&right.created_at))
                .then_with(|| left.id.cmp(&right.id))
        })
        .map(|binding| binding.config)
        .unwrap_or_default()
}

fn insert_new_binding(
    bindings: &mut PresenceMap,
    assistant: &str,
    secret_generation: u64,
    config: PresenceConfig,
) -> PresenceBinding {
    let id = loop {
        let candidate = random_hex(PRESENCE_BINDING_HEX_LEN / 2);
        if !bindings.contains_key(&candidate) {
            break candidate;
        }
    };
    let binding = PresenceBinding {
        id: id.clone(),
        assistant: assistant.to_string(),
        created_at: now_rfc3339(),
        secret_generation,
        revoked: false,
        revoked_at: None,
        config,
    };
    bindings.insert(id, binding.clone());
    binding
}
