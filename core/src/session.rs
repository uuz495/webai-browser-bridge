use crate::provider::ProviderKind;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResultRole {
    #[serde(rename = "final")]
    Final,
    #[serde(rename = "connector-intermediate")]
    ConnectorIntermediate,
}

/// The immutable provider outcome carried through lifecycle-only Confirmed/Reaped states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskOutcome {
    Success,
    Error,
    Cancelled,
}

impl TaskOutcome {
    pub fn from_result(
        state: SessionState,
        result_text: Option<&str>,
        error_kind: Option<&str>,
    ) -> Option<Self> {
        match state {
            SessionState::Cancelled => Some(Self::Cancelled),
            SessionState::Error => Some(Self::Error),
            SessionState::Done => {
                if non_empty(error_kind).is_some() {
                    Some(Self::Error)
                } else if result_text.is_some() {
                    Some(Self::Success)
                } else {
                    None
                }
            }
            SessionState::Confirmed | SessionState::Reaped => {
                if non_empty(error_kind) == Some("cancelled") {
                    Some(Self::Cancelled)
                } else if non_empty(error_kind).is_some() {
                    Some(Self::Error)
                } else if result_text.is_some() {
                    Some(Self::Success)
                } else {
                    None
                }
            }
            SessionState::Queued
            | SessionState::Running
            | SessionState::Deferred
            | SessionState::Cancelling => None,
        }
    }
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

impl fmt::Display for ResultRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Final => "final",
            Self::ConnectorIntermediate => "connector-intermediate",
        })
    }
}

impl FromStr for ResultRole {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "final" => Ok(Self::Final),
            "connector-intermediate" => Ok(Self::ConnectorIntermediate),
            other => Err(format!("unknown result role: {other}")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActivityRequirement {
    #[serde(rename = "pro-thinking")]
    ProThinking,
    #[serde(rename = "thinking-evidence")]
    ThinkingEvidence,
    #[serde(rename = "not-required")]
    NotRequired,
}

impl fmt::Display for ActivityRequirement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ProThinking => "pro-thinking",
            Self::ThinkingEvidence => "thinking-evidence",
            Self::NotRequired => "not-required",
        })
    }
}

impl FromStr for ActivityRequirement {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "pro-thinking" => Ok(Self::ProThinking),
            "thinking-evidence" => Ok(Self::ThinkingEvidence),
            "not-required" => Ok(Self::NotRequired),
            other => Err(format!("unknown Activity requirement: {other}")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpectedResultContract {
    pub result_role: ResultRole,
    pub activity_requirement: ActivityRequirement,
}

impl ExpectedResultContract {
    pub fn for_submission(provider: ProviderKind, model_alias: Option<&str>) -> Self {
        match (provider, model_alias) {
            (ProviderKind::Chatgpt, Some("chatgpt-thinking-max")) => Self {
                result_role: ResultRole::ConnectorIntermediate,
                activity_requirement: ActivityRequirement::NotRequired,
            },
            (ProviderKind::Chatgpt, Some("chatgpt-chat")) => Self {
                result_role: ResultRole::Final,
                activity_requirement: ActivityRequirement::NotRequired,
            },
            (ProviderKind::Chatgpt, _) => Self {
                result_role: ResultRole::Final,
                activity_requirement: ActivityRequirement::ProThinking,
            },
            _ => Self {
                result_role: ResultRole::Final,
                activity_requirement: ActivityRequirement::NotRequired,
            },
        }
    }

    /// Extra High is also the bounded final replacement for a routed strict-Pro task.
    /// Connector intermediates are unambiguously marked by the trusted connector prefix
    /// that the executor adds before handing the request to the browser; an XHigh task
    /// without that prefix is a normal final turn and must retain thinking provenance.
    pub fn for_submission_with_prompt(
        provider: ProviderKind,
        model_alias: Option<&str>,
        prompt: &str,
    ) -> Self {
        if provider == ProviderKind::Chatgpt
            && model_alias == Some("chatgpt-thinking-max")
            && !matches!(
                prompt.lines().next().map(str::trim),
                Some("@GitHub") | Some("@Google Drive") | Some("@GitHub @Google Drive")
            )
        {
            return Self {
                result_role: ResultRole::Final,
                activity_requirement: ActivityRequirement::ThinkingEvidence,
            };
        }
        Self::for_submission(provider, model_alias)
    }

    pub fn from_persisted(result_role: &str, activity_requirement: &str) -> Result<Self, String> {
        let contract = Self {
            result_role: result_role.parse()?,
            activity_requirement: activity_requirement.parse()?,
        };
        if contract.result_role == ResultRole::ConnectorIntermediate
            && contract.activity_requirement != ActivityRequirement::NotRequired
        {
            return Err(
                "connector-intermediate results cannot require Pro Activity verification"
                    .to_string(),
            );
        }
        Ok(contract)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Queued,
    Running,
    /// A submitted web turn must wait until `not_before` before it may be re-queued. Deferred
    /// sessions hold neither a provider permit nor a workflow queue slot.
    Deferred,
    /// Cancellation was requested and the worker is releasing its permit and terminating any
    /// provider-side process. This is deliberately non-terminal.
    Cancelling,
    /// The worker and provider-side process have stopped and the permit has been released.
    Cancelled,
    Done,
    Error,
    Confirmed,
    Reaped,
}

impl SessionState {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Cancelled | Self::Done | Self::Error | Self::Confirmed | Self::Reaped
        )
    }

    pub fn can_transition_to(self, next: SessionState) -> bool {
        use SessionState::*;
        matches!(
            (self, next),
            (Queued, Running)
                | (Queued, Cancelling)
                | (Queued, Error)
                | (Queued, Reaped)
                | (Running, Deferred)
                | (Running, Cancelling)
                | (Running, Done)
                | (Running, Error)
                | (Deferred, Queued)
                | (Deferred, Cancelling)
                | (Deferred, Error)
                | (Deferred, Reaped)
                | (Cancelling, Cancelled)
                | (Cancelled, Confirmed)
                | (Cancelled, Reaped)
                | (Done, Confirmed)
                | (Done, Reaped)
                | (Error, Confirmed)
                | (Error, Reaped)
                | (Confirmed, Reaped)
        ) || self == next
    }
}

impl fmt::Display for SessionState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Deferred => "deferred",
            Self::Cancelling => "cancelling",
            Self::Cancelled => "cancelled",
            Self::Done => "done",
            Self::Error => "error",
            Self::Confirmed => "confirmed",
            Self::Reaped => "reaped",
        };
        f.write_str(value)
    }
}

impl FromStr for SessionState {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "queued" => Ok(Self::Queued),
            "running" => Ok(Self::Running),
            "deferred" => Ok(Self::Deferred),
            "cancelling" => Ok(Self::Cancelling),
            "cancelled" => Ok(Self::Cancelled),
            "done" => Ok(Self::Done),
            "error" => Ok(Self::Error),
            "confirmed" => Ok(Self::Confirmed),
            "reaped" => Ok(Self::Reaped),
            other => Err(format!("unknown session state: {other}")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum TabState {
    Open,
    /// Stage M (review fix): a reaper has CLAIMED this kept-open tab for reclamation and is about to
    /// close it. The claim flips `Open -> Reclaiming` atomically under the registry lock BEFORE the
    /// async browser close, and `accept_followup` requires `Open`, so a follow-up can never be
    /// accepted against a tab that is already being reclaimed (closes the select→close TOCTOU). It is
    /// a transient state: the reaper flips it to `Reclaimed` after the close. If the daemon crashes
    /// mid-close it stays `Reclaiming`, and the tab sweep treats `Reclaiming` like `Open` so the
    /// interrupted reclaim is retried (idempotently) rather than leaking.
    Reclaiming,
    Closed,
    Reclaimed,
    Orphaned,
    #[default]
    None,
}

impl fmt::Display for TabState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = match self {
            Self::Open => "open",
            Self::Reclaiming => "reclaiming",
            Self::Closed => "closed",
            Self::Reclaimed => "reclaimed",
            Self::Orphaned => "orphaned",
            Self::None => "none",
        };
        f.write_str(value)
    }
}

impl FromStr for TabState {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "open" => Ok(Self::Open),
            "reclaiming" => Ok(Self::Reclaiming),
            "closed" => Ok(Self::Closed),
            "reclaimed" => Ok(Self::Reclaimed),
            "orphaned" => Ok(Self::Orphaned),
            "none" => Ok(Self::None),
            other => Err(format!("unknown tab state: {other}")),
        }
    }
}

fn default_one_shot() -> bool {
    true
}

fn default_model_attempt() -> u32 {
    1
}

fn default_mini_retry_reconstructable() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: String,
    pub provider: ProviderKind,
    pub model_alias: Option<String>,
    pub model_id: Option<String>,
    pub state: SessionState,
    pub prompt: String,
    pub attachments: Vec<String>,
    pub out_dir: Option<String>,
    #[serde(default = "default_one_shot")]
    pub one_shot: bool,
    #[serde(default)]
    pub expects_followup: bool,
    /// Stage M: when set, this session is a FOLLOW-UP that reuses the kept-open browser tab of the
    /// named parent session (driven by the parent tab's #ckpt nonce) instead of opening a fresh
    /// temp-chat. A root (non-follow-up) session has `None`. Optional + serde-default so existing
    /// rows / wire payloads deserialize unchanged.
    #[serde(default)]
    pub parent_task_id: Option<String>,
    /// Zero for a root; monotonically increasing within that root's direct follow-up chain.
    #[serde(default)]
    pub conversation_seq: u64,
    /// Persisted dispatch intent. Older rows default to the strict `implement` behavior.
    #[serde(default)]
    pub intent: Option<String>,
    /// Fair-scheduling group. A root defaults to its task id and a follow-up to its root id.
    #[serde(default)]
    pub queue_group_id: Option<String>,
    /// RFC3339 retry deadline while `state == deferred`.
    #[serde(default)]
    pub not_before: Option<String>,
    /// One-based count of actual model submissions across daemon-managed retries.
    #[serde(default = "default_model_attempt")]
    pub model_attempt: u32,
    /// Retry entrypoint selected by the runner, currently `atlas_mini`.
    #[serde(default)]
    pub retry_mode: Option<String>,
    /// False when a post-submit retry cannot reconstruct required shared sandbox state.
    #[serde(default = "default_mini_retry_reconstructable")]
    pub mini_retry_reconstructable: bool,
    #[serde(default)]
    pub tab_state: TabState,
    #[serde(default)]
    pub tab_deadline: Option<String>,
    pub result_text: Option<String>,
    pub error_kind: Option<String>,
    pub error_message: Option<String>,
    pub created_at: String,
    pub queued_at: String,
    pub started_at: Option<String>,
    /// Start of the current provider attempt. Unlike `started_at`, this resets after Deferred.
    #[serde(default)]
    pub attempt_started_at: Option<String>,
    pub completed_at: Option<String>,
    pub updated_at: String,
    pub confirmed_at: Option<String>,
    pub reaped_at: Option<String>,
}

impl SessionRecord {
    pub fn is_finished(&self) -> bool {
        matches!(
            self.state,
            SessionState::Cancelled | SessionState::Done | SessionState::Error
        )
    }

    pub fn terminal_outcome(&self) -> Option<TaskOutcome> {
        TaskOutcome::from_result(
            self.state,
            self.result_text.as_deref(),
            self.error_kind.as_deref(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ActivityRequirement, ExpectedResultContract, ResultRole, SessionRecord, SessionState,
        TabState, TaskOutcome,
    };
    use crate::provider::ProviderKind;

    #[test]
    fn ordinary_chat_final_does_not_require_pro_activity() {
        assert_eq!(
            ExpectedResultContract::for_submission(ProviderKind::Chatgpt, Some("chatgpt-chat"),),
            ExpectedResultContract {
                result_role: ResultRole::Final,
                activity_requirement: ActivityRequirement::NotRequired,
            }
        );
    }

    #[test]
    fn xhigh_snapshot_turn_is_final_but_prefixed_connector_turn_is_intermediate() {
        let replacement = ExpectedResultContract::for_submission_with_prompt(
            ProviderKind::Chatgpt,
            Some("chatgpt-thinking-max"),
            "# Pro investigate\nUse the uploaded canonical snapshot.",
        );
        assert_eq!(replacement.result_role, ResultRole::Final);
        assert_eq!(
            replacement.activity_requirement,
            ActivityRequirement::ThinkingEvidence
        );

        let connector = ExpectedResultContract::for_submission_with_prompt(
            ProviderKind::Chatgpt,
            Some("chatgpt-thinking-max"),
            "@GitHub @Google Drive\nFind connector evidence.",
        );
        assert_eq!(connector.result_role, ResultRole::ConnectorIntermediate);
        assert_eq!(
            connector.activity_requirement,
            ActivityRequirement::NotRequired
        );
    }

    #[test]
    fn state_machine_allows_expected_transitions() {
        assert!(SessionState::Queued.can_transition_to(SessionState::Running));
        assert!(SessionState::Running.can_transition_to(SessionState::Deferred));
        assert!(SessionState::Running.can_transition_to(SessionState::Cancelling));
        assert!(SessionState::Cancelling.can_transition_to(SessionState::Cancelled));
        assert!(SessionState::Deferred.can_transition_to(SessionState::Queued));
        assert!(SessionState::Running.can_transition_to(SessionState::Done));
        assert!(SessionState::Done.can_transition_to(SessionState::Confirmed));
        assert!(SessionState::Confirmed.can_transition_to(SessionState::Reaped));
        assert!(!SessionState::Done.can_transition_to(SessionState::Running));
        assert!(!SessionState::Reaped.can_transition_to(SessionState::Queued));
    }

    #[test]
    fn terminal_outcome_survives_confirmed_and_reaped_lifecycle_states() {
        assert_eq!(
            TaskOutcome::from_result(SessionState::Confirmed, None, Some("runner_timeout"),),
            Some(TaskOutcome::Error),
        );
        assert_eq!(
            TaskOutcome::from_result(SessionState::Reaped, None, Some("cancelled")),
            Some(TaskOutcome::Cancelled),
        );
        assert_eq!(
            TaskOutcome::from_result(SessionState::Confirmed, Some("answer"), None),
            Some(TaskOutcome::Success),
        );
        assert_eq!(
            TaskOutcome::from_result(SessionState::Done, Some("  "), None),
            Some(TaskOutcome::Success),
        );
        assert_eq!(
            TaskOutcome::from_result(SessionState::Reaped, None, None),
            None,
        );
    }

    #[test]
    fn state_round_trips_as_wire_value() {
        assert_eq!(SessionState::Running.to_string(), "running");
        assert_eq!("done".parse::<SessionState>().unwrap(), SessionState::Done);
        assert_eq!(
            "cancelled".parse::<SessionState>().unwrap(),
            SessionState::Cancelled
        );
        assert!("finished".parse::<SessionState>().is_err());
    }

    #[test]
    fn tab_state_round_trips_as_wire_value() {
        assert_eq!(TabState::Open.to_string(), "open");
        assert_eq!(
            "reclaimed".parse::<TabState>().unwrap(),
            TabState::Reclaimed
        );
        assert!("missing".parse::<TabState>().is_err());
    }

    #[test]
    fn session_record_serde_defaults_tab_lifecycle_fields() {
        let raw = serde_json::json!({
            "id": "task-defaults",
            "provider": "chatgpt",
            "model_alias": null,
            "model_id": null,
            "state": "queued",
            "prompt": "hello",
            "attachments": [],
            "out_dir": null,
            "result_text": null,
            "error_kind": null,
            "error_message": null,
            "created_at": "2026-06-19T04:43:00Z",
            "queued_at": "2026-06-19T04:43:00Z",
            "started_at": null,
            "completed_at": null,
            "updated_at": "2026-06-19T04:43:00Z",
            "confirmed_at": null,
            "reaped_at": null
        });

        let record: SessionRecord = serde_json::from_value(raw).unwrap();
        assert!(record.one_shot);
        assert!(!record.expects_followup);
        assert_eq!(record.tab_state, TabState::None);
        assert_eq!(record.tab_deadline, None);
        assert_eq!(record.parent_task_id, None);
        assert_eq!(record.intent, None);
        assert_eq!(record.queue_group_id, None);
        assert_eq!(record.not_before, None);
        assert_eq!(record.model_attempt, 1);
        assert_eq!(record.retry_mode, None);
        assert!(record.mini_retry_reconstructable);
    }
}
