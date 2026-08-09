use crate::cancel::TaskCancellation;
use crate::registry::{Registry, RegistryError, TransitionOutcome};
use crate::session::{SessionRecord, TaskOutcome};
use std::time::Duration;
use tracing::{error, warn};

#[cfg(not(test))]
const TERMINAL_RETRY_INTERVAL: Duration = Duration::from_secs(2);
#[cfg(test)]
const TERMINAL_RETRY_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Debug, Clone)]
pub enum TerminalIntent {
    Done {
        task_id: String,
        model_id: Option<String>,
        text: String,
        out_dir: Option<String>,
    },
    Error {
        task_id: String,
        error_kind: String,
        error_message: String,
    },
    Cancelled {
        task_id: String,
    },
}

impl TerminalIntent {
    pub fn done(
        task_id: impl Into<String>,
        model_id: Option<String>,
        text: String,
        out_dir: Option<String>,
    ) -> Self {
        Self::Done {
            task_id: task_id.into(),
            model_id,
            text,
            out_dir,
        }
    }

    pub fn error(
        task_id: impl Into<String>,
        error_kind: impl Into<String>,
        error_message: String,
    ) -> Self {
        Self::Error {
            task_id: task_id.into(),
            error_kind: error_kind.into(),
            error_message,
        }
    }

    pub fn cancelled(task_id: impl Into<String>) -> Self {
        Self::Cancelled {
            task_id: task_id.into(),
        }
    }

    pub fn task_id(&self) -> &str {
        match self {
            Self::Done { task_id, .. }
            | Self::Error { task_id, .. }
            | Self::Cancelled { task_id } => task_id,
        }
    }

    fn commit(&self, registry: &Registry) -> Result<TransitionOutcome, RegistryError> {
        match self {
            Self::Done {
                task_id,
                model_id,
                text,
                out_dir,
            } => registry.mark_done_with_outcome(
                task_id,
                model_id.clone(),
                text.clone(),
                out_dir.clone(),
            ),
            Self::Error {
                task_id,
                error_kind,
                error_message,
            } => registry.mark_error_with_outcome(task_id, error_kind, error_message.clone()),
            Self::Cancelled { task_id } => registry.mark_cancelled_with_outcome(task_id),
        }
    }
}

#[derive(Debug)]
pub enum TerminalPersistence {
    Committed(TransitionOutcome),
    Superseded(SessionRecord),
    CancellationRequested,
    Missing,
}

/// Retry a consumed provider result until its terminal registry transition is durably committed.
/// The caller should release its provider permit before awaiting this function, but retain the
/// cancellation token and worker task. This separates queue capacity from terminal-write ownership.
pub async fn persist_terminal_until_settled(
    registry: &Registry,
    intent: &TerminalIntent,
    cancellation: Option<&TaskCancellation>,
) -> TerminalPersistence {
    let mut failures = 0_u64;
    loop {
        match intent.commit(registry) {
            Ok(outcome) => return TerminalPersistence::Committed(outcome),
            Err(RegistryError::InvalidTransition { .. }) => match registry.get(intent.task_id()) {
                Ok(record) => return TerminalPersistence::Superseded(record),
                Err(RegistryError::NotFound(_)) => return TerminalPersistence::Missing,
                Err(err) => {
                    failures = failures.saturating_add(1);
                    log_retry(intent.task_id(), failures, &err);
                }
            },
            Err(RegistryError::NotFound(_)) => return TerminalPersistence::Missing,
            Err(err) => {
                failures = failures.saturating_add(1);
                log_retry(intent.task_id(), failures, &err);
            }
        }

        if let Some(cancellation) = cancellation {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    return TerminalPersistence::CancellationRequested;
                }
                _ = tokio::time::sleep(TERMINAL_RETRY_INTERVAL) => {}
            }
        } else {
            tokio::time::sleep(TERMINAL_RETRY_INTERVAL).await;
        }
    }
}

fn log_retry(task_id: &str, failures: u64, err: &RegistryError) {
    if failures == 1 || failures.is_multiple_of(30) {
        warn!(
            task_id,
            failures,
            error = %err,
            "terminal transition not yet persisted; worker retains retry ownership"
        );
    }
    if failures == u64::MAX {
        error!(task_id, error = %err, "terminal transition retry counter saturated");
    }
}

pub fn terminal_matches_intent(record: &SessionRecord, intent: &TerminalIntent) -> bool {
    match intent {
        TerminalIntent::Done { .. } => record.terminal_outcome() == Some(TaskOutcome::Success),
        TerminalIntent::Error { .. } => record.terminal_outcome() == Some(TaskOutcome::Error),
        TerminalIntent::Cancelled { .. } => {
            record.terminal_outcome() == Some(TaskOutcome::Cancelled)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ProviderKind;
    use crate::registry::NewSession;
    use crate::session::SessionState;

    fn running_registry() -> (Registry, String) {
        let registry = Registry::in_memory().unwrap();
        let session = registry
            .create_session(NewSession {
                provider: ProviderKind::Nvidia,
                model_alias: None,
                prompt: "test".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        registry.mark_running(&session.id).unwrap();
        (registry, session.id)
    }

    #[tokio::test]
    async fn retries_done_error_and_cancelled_after_transaction_failure() {
        let (done_registry, done_id) = running_registry();
        done_registry.inject_transition_failure_before_commit();
        let done = persist_terminal_until_settled(
            &done_registry,
            &TerminalIntent::done(&done_id, None, "answer".to_string(), None),
            None,
        )
        .await;
        assert!(matches!(
            done,
            TerminalPersistence::Committed(TransitionOutcome {
                transitioned: true,
                ..
            })
        ));
        assert_eq!(
            done_registry.get(&done_id).unwrap().state,
            SessionState::Done
        );

        let (error_registry, error_id) = running_registry();
        error_registry.inject_transition_failure_before_commit();
        let error = persist_terminal_until_settled(
            &error_registry,
            &TerminalIntent::error(&error_id, "provider", "failed".to_string()),
            None,
        )
        .await;
        assert!(matches!(
            error,
            TerminalPersistence::Committed(TransitionOutcome {
                transitioned: true,
                ..
            })
        ));
        assert_eq!(
            error_registry.get(&error_id).unwrap().state,
            SessionState::Error
        );

        let (cancel_registry, cancel_id) = running_registry();
        cancel_registry.request_cancel(&cancel_id).unwrap();
        cancel_registry.inject_transition_failure_before_commit();
        let cancelled = persist_terminal_until_settled(
            &cancel_registry,
            &TerminalIntent::cancelled(&cancel_id),
            None,
        )
        .await;
        assert!(matches!(
            cancelled,
            TerminalPersistence::Committed(TransitionOutcome {
                transitioned: true,
                ..
            })
        ));
        assert_eq!(
            cancel_registry.get(&cancel_id).unwrap().state,
            SessionState::Cancelled
        );
    }

    #[tokio::test]
    async fn cancellation_or_an_existing_terminal_state_supersedes_retry_owner() {
        let (registry, task_id) = running_registry();
        registry.request_cancel(&task_id).unwrap();
        let superseded = persist_terminal_until_settled(
            &registry,
            &TerminalIntent::done(&task_id, None, "late".to_string(), None),
            None,
        )
        .await;
        assert!(matches!(
            superseded,
            TerminalPersistence::Superseded(SessionRecord {
                state: SessionState::Cancelling,
                ..
            })
        ));
    }

    #[test]
    fn confirmed_lifecycle_state_does_not_erase_terminal_outcome() {
        let (registry, task_id) = running_registry();
        registry
            .mark_error(&task_id, "runner_timeout", "timed out".to_string())
            .unwrap();
        let confirmed = registry.mark_confirmed(&task_id).unwrap();
        assert!(!terminal_matches_intent(
            &confirmed,
            &TerminalIntent::done(&task_id, None, "late answer".to_string(), None),
        ));
        assert!(terminal_matches_intent(
            &confirmed,
            &TerminalIntent::error(&task_id, "runner_timeout", "timed out".to_string()),
        ));
    }
}
