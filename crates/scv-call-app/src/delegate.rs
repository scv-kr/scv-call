//! Phase 2 delegation: hand a claimed edit task's work to a local coding
//! agent. The turn runner lives in
//! `scv_call_delegate`; this module owns the `App` integration: claimed-task and
//! edit-kind gating, per-workspace agent enablement, environment and model
//! wiring, and the per-`App` [`Delegations`] handle.

use std::path::Path;
use std::sync::Mutex;

use scv_call_core::{AgentDef, Task, TaskKind, TaskState};
use scv_call_delegate::adapter::AgentKind;
use scv_call_delegate::runner::{DelegateError, Delegations, ReadResult, SessionRecord, TurnState};

use super::{App, AppError};

/// Structured classification of delegate runner failures for the tool
/// surface. Mirrors `scv_call_delegate::runner::DelegateError` so callers
/// without an scv-call-delegate dependency can match on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DelegateFailure {
    UnknownSession,
    TurnRunning,
    TooLarge,
}

fn turn_error(error: DelegateError) -> AppError {
    match error {
        DelegateError::Other(err) => AppError::Other(err),
        other => AppError::Delegate(other),
    }
}

impl AppError {
    /// Classify a delegate runner failure, if this error is one.
    pub fn delegate_failure(&self) -> Option<DelegateFailure> {
        match self {
            AppError::Delegate(DelegateError::UnknownSession) => {
                Some(DelegateFailure::UnknownSession)
            }
            AppError::Delegate(DelegateError::Busy) => Some(DelegateFailure::TurnRunning),
            AppError::Delegate(DelegateError::TooLarge) => Some(DelegateFailure::TooLarge),
            _ => None,
        }
    }
}

/// Lazily opened [`Delegations`] plus test-only program overrides.
/// `Delegations::open` marks `Running`/`Cancelling` turns `Lost`, so the
/// handle is opened once per `App` and then shared.
pub(crate) struct DelegateState {
    open: Mutex<Option<Delegations>>,
    overrides: Mutex<Vec<(AgentKind, Vec<String>)>>,
}

impl DelegateState {
    pub(crate) fn new() -> Self {
        Self {
            open: Mutex::new(None),
            overrides: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn add_override(&self, kind: AgentKind, argv_prefix: Vec<String>) {
        self.overrides
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .push((kind, argv_prefix));
    }

    pub(crate) fn get(&self, state_dir: &Path) -> Result<Delegations, AppError> {
        let mut slot = self.open.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(delegations) = slot.as_ref() {
            return Ok(delegations.clone());
        }
        let root = state_dir.to_path_buf();
        let mut delegations = Delegations::open(state_dir)
            .map_err(AppError::Other)?
            .with_before_turn(move |task_id| {
                super::bump_write_generation_file(&root, task_id, "delegate turn")
                    .map(|_| ())
                    .map_err(anyhow::Error::msg)
            });
        for (kind, prefix) in self
            .overrides
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .iter()
        {
            delegations = delegations.with_program_override(*kind, prefix.clone());
        }
        *slot = Some(delegations.clone());
        Ok(delegations)
    }
}

impl App {
    /// Test hook mirroring `Delegations::with_program_override`: run a fake
    /// agent script instead of the real agent binary.
    #[doc(hidden)]
    pub fn with_program_override(self, kind: AgentKind, argv_prefix: Vec<String>) -> Self {
        self.delegate_state.add_override(kind, argv_prefix);
        self
    }

    /// Start a delegated turn with the workspace-enabled `agent`.
    pub fn delegate_start(
        &self,
        assistant: &str,
        task_id: &str,
        agent: &str,
        instructions: &str,
    ) -> Result<SessionRecord, AppError> {
        let lock = self.task_lock(task_id);
        let _guard = lock.lock();
        let task = self.claimed_task(assistant, task_id)?;
        let def = self.enabled_agent(&task, agent)?;
        let kind = AgentKind::parse(&def.agent)
            .ok_or_else(|| AppError::AgentNotEnabled(def.agent.clone()))?;
        let delegations = self.delegate_state.get(self.store.state_dir())?;
        let state = self.checks.lock();
        Self::reject_if_submitting(&state, task_id)?;
        self.require_still_accepted(&task)?;
        delegations
            .with_sandbox(self.sandbox_for(&task)?)
            .start(
                &task.id,
                &task.workspace,
                kind,
                def.model.clone(),
                &delegate_env(&def),
                instructions,
            )
            .map_err(turn_error)
    }

    /// Send a follow-up message to a delegated session, starting another
    /// turn with the same agent. The environment comes from that agent's
    /// current workspace enablement.
    pub fn delegate_send(
        &self,
        assistant: &str,
        task_id: &str,
        session_id: &str,
        message: &str,
    ) -> Result<SessionRecord, AppError> {
        let lock = self.task_lock(task_id);
        let _guard = lock.lock();
        let task = self.claimed_task(assistant, task_id)?;
        Self::require_edit(&task)?;
        let delegations = self.delegate_state.get(self.store.state_dir())?;
        let agent_name = delegations
            .sessions(&task.id)?
            .into_iter()
            .find(|record| record.id == session_id)
            .map(|record| record.agent.name().to_string())
            .ok_or(DelegateError::UnknownSession)?;
        let def = self.enabled_agent(&task, &agent_name)?;
        let state = self.checks.lock();
        Self::reject_if_submitting(&state, task_id)?;
        self.require_still_accepted(&task)?;
        delegations
            .with_sandbox(self.sandbox_for(&task)?)
            .send(
                &task.id,
                session_id,
                &task.workspace,
                &delegate_env(&def),
                message,
            )
            .map_err(turn_error)
    }

    fn reject_if_submitting(state: &super::CheckState, task_id: &str) -> Result<(), AppError> {
        if state.submitting.contains(task_id) {
            return Err(AppError::NotClaimed(task_id.to_string()));
        }
        Ok(())
    }

    /// Re-check the claim under the checks lock, like `run_check`: the task
    /// may have been submitted (or taken) between validation and turn
    /// registration.
    fn require_still_accepted(&self, task: &Task) -> Result<(), AppError> {
        let still_accepted = match self.store.get(&task.id) {
            Ok(current) => {
                current.assistant == task.assistant
                    && current.epoch == task.epoch
                    && current.workspace == task.workspace
                    && current.kind == task.kind
                    && current.state == TaskState::Accepted
            }
            Err(_) => false,
        };
        if !still_accepted {
            return Err(AppError::NotClaimed(task.id.clone()));
        }
        Ok(())
    }

    /// Read delegated turn events after `cursor`.
    pub fn delegate_read(
        &self,
        assistant: &str,
        task_id: &str,
        session_id: &str,
        cursor: Option<u64>,
    ) -> Result<ReadResult, AppError> {
        let task = self.claimed_task(assistant, task_id)?;
        Self::require_edit(&task)?;
        let delegations = self.delegate_state.get(self.store.state_dir())?;
        Ok(delegations.read(&task.id, session_id, cursor)?)
    }

    /// Ask the running delegated turn to stop; returns at once.
    pub fn delegate_cancel(
        &self,
        assistant: &str,
        task_id: &str,
        session_id: &str,
    ) -> Result<TurnState, AppError> {
        let task = self.claimed_task(assistant, task_id)?;
        Self::require_edit(&task)?;
        let delegations = self.delegate_state.get(self.store.state_dir())?;
        Ok(delegations.cancel(&task.id, session_id)?)
    }

    /// Summaries of every delegated session, for the submitted task result.
    pub(crate) fn delegation_summaries(
        &self,
        task_id: &str,
    ) -> Result<Vec<scv_call_core::DelegationSummary>, AppError> {
        let delegations = self.delegate_state.get(self.store.state_dir())?;
        let mut summaries = Vec::new();
        for record in delegations.sessions(task_id)? {
            summaries.push(scv_call_core::DelegationSummary {
                session_id: record.id,
                agent: record.agent.name().to_string(),
                turns: record
                    .turns
                    .iter()
                    .map(|turn| turn_state_name(turn.state))
                    .collect(),
            });
        }
        Ok(summaries)
    }

    fn enabled_agent(&self, task: &Task, agent: &str) -> Result<AgentDef, AppError> {
        Self::require_edit(task)?;
        self.store
            .list_agents(&task.workspace)?
            .into_iter()
            .find(|def| def.agent == agent)
            .ok_or_else(|| AppError::AgentNotEnabled(agent.to_string()))
    }

    fn require_edit(task: &Task) -> Result<(), AppError> {
        if task.kind != TaskKind::Edit {
            return Err(AppError::DelegationNeedsEdit);
        }
        Ok(())
    }
}

/// `BASE_ENV_PASS` plus the workspace-enabled `--env` names, like checks.
fn delegate_env(def: &AgentDef) -> Vec<String> {
    scv_call_core::BASE_ENV_PASS
        .iter()
        .map(|name| (*name).to_string())
        .chain(def.env_pass.iter().cloned())
        .collect()
}

/// Tool-facing spelling of a turn state (matches the runner's lowercase
/// serialization).
fn turn_state_name(state: TurnState) -> String {
    match state {
        TurnState::Running => "running",
        TurnState::Cancelling => "cancelling",
        TurnState::Completed => "completed",
        TurnState::Failed => "failed",
        TurnState::Cancelled => "cancelled",
        TurnState::Lost => "lost",
    }
    .to_string()
}
