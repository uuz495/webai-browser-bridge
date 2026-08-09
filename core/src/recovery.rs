use crate::cancel::CancellationRegistry;
use crate::provider::chatgpt::{
    poll_until_terminal_then_cleanup, read_runner_status_blocking, terminate_runner_for_out_dir,
    RunnerStatus,
};
use crate::provider::{ProviderError, ProviderKind, ProviderRunResult};
use crate::queue::Scheduler;
use crate::reaper::Reaper;
use crate::registry::{RecoveryCursor, Registry, RegistryError, RECOVERY_PAGE_SIZE};
use crate::session::{ExpectedResultContract, SessionRecord, SessionState};
use crate::terminal::{persist_terminal_until_settled, TerminalIntent, TerminalPersistence};
use chrono::{DateTime, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tracing::{error, warn};

#[derive(Debug, thiserror::Error)]
pub enum RecoveryError {
    #[error("registry error: {0}")]
    Registry(#[from] RegistryError),
    #[error("provider error: {0}")]
    Provider(#[from] ProviderError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RecoveryReport {
    pub inspected: usize,
    pub finalized: usize,
    pub resumed: usize,
    pub marked_error: usize,
}

type DeferredDispatch = Arc<dyn Fn(SessionRecord) + Send + Sync>;
type TerminalDispatch = Arc<dyn Fn(&str, bool) + Send + Sync>;

#[derive(Clone)]
struct RecoveryPollRuntime {
    registry: Arc<Registry>,
    scheduler: Scheduler,
    poll_interval: Duration,
    max_wait: Duration,
    retry_min: Duration,
    max_model_attempts: u32,
    cancellations: CancellationRegistry,
    deferred_dispatch: Option<DeferredDispatch>,
    terminal_dispatch: Option<TerminalDispatch>,
    reaper: Option<Reaper>,
}

#[derive(Clone)]
pub struct RecoveryManager {
    registry: Arc<Registry>,
    scheduler: Scheduler,
    poll_interval: Duration,
    max_wait: Duration,
    stale_threshold: Duration,
    retry_min: Duration,
    max_model_attempts: u32,
    cancellations: CancellationRegistry,
    deferred_dispatch: Option<DeferredDispatch>,
    terminal_dispatch: Option<TerminalDispatch>,
    reaper: Option<Reaper>,
}

impl RecoveryManager {
    pub fn new(
        registry: Arc<Registry>,
        scheduler: Scheduler,
        poll_interval: Duration,
        max_wait: Duration,
        stale_threshold: Duration,
    ) -> Self {
        Self {
            registry,
            scheduler,
            poll_interval,
            max_wait,
            stale_threshold,
            retry_min: Duration::from_secs(600),
            max_model_attempts: 3,
            cancellations: CancellationRegistry::default(),
            deferred_dispatch: None,
            terminal_dispatch: None,
            reaper: None,
        }
    }

    pub fn with_runtime(
        mut self,
        retry_min: Duration,
        max_model_attempts: u32,
        cancellations: CancellationRegistry,
        deferred_dispatch: DeferredDispatch,
        terminal_dispatch: TerminalDispatch,
        reaper: Reaper,
    ) -> Self {
        self.retry_min = retry_min;
        self.max_model_attempts = max_model_attempts.max(1);
        self.cancellations = cancellations;
        self.deferred_dispatch = Some(deferred_dispatch);
        self.terminal_dispatch = Some(terminal_dispatch);
        self.reaper = Some(reaper);
        self
    }

    async fn persist_startup_terminal(
        &self,
        intent: TerminalIntent,
        succeeded: bool,
    ) -> Result<(), RecoveryError> {
        let task_id = intent.task_id().to_string();
        let cancellation = self.cancellations.token_for(&task_id);
        match persist_terminal_until_settled(&self.registry, &intent, Some(&cancellation)).await {
            TerminalPersistence::Committed(_) => {
                if let Some(dispatch) = self.terminal_dispatch.as_ref() {
                    dispatch(&task_id, succeeded);
                }
            }
            TerminalPersistence::Superseded(record) if record.state == SessionState::Cancelling => {
                finalize_recovery_cancellation(
                    &self.registry,
                    &self.cancellations,
                    self.terminal_dispatch.as_ref(),
                    self.reaper.as_ref(),
                    &task_id,
                )
                .await;
            }
            TerminalPersistence::CancellationRequested => {
                finalize_recovery_cancellation(
                    &self.registry,
                    &self.cancellations,
                    self.terminal_dispatch.as_ref(),
                    self.reaper.as_ref(),
                    &task_id,
                )
                .await;
            }
            TerminalPersistence::Superseded(record) => {
                warn!(task_id, state = %record.state, "startup recovery terminal write lost a competing transition");
            }
            TerminalPersistence::Missing => {
                return Err(RegistryError::NotFound(task_id).into());
            }
        }
        self.cancellations.remove(&task_id);
        Ok(())
    }

    pub async fn reconcile_startup(&self) -> Result<RecoveryReport, RecoveryError> {
        let mut report = RecoveryReport::default();
        let mut cursor: Option<RecoveryCursor> = None;
        loop {
            let running = self.registry.list_recovery_page(
                SessionState::Running,
                cursor.as_ref(),
                RECOVERY_PAGE_SIZE,
            )?;
            let Some(last) = running.last() else {
                break;
            };
            let next_cursor = RecoveryCursor::from_record(SessionState::Running, last);
            report.inspected = report.inspected.saturating_add(running.len());
            for session in running {
                let expected_result = match self.registry.expected_result_contract(&session.id) {
                    Ok(contract) => contract,
                    Err(err) => {
                        self.persist_startup_terminal(
                            TerminalIntent::error(
                                &session.id,
                                "result_contract",
                                format!("failed to load persisted result contract: {err}"),
                            ),
                            false,
                        )
                        .await?;
                        report.marked_error += 1;
                        continue;
                    }
                };
                let out_dir = session.out_dir.as_ref().map(PathBuf::from);
                let status = match out_dir.as_deref() {
                    Some(out_dir) if session.provider.is_web() => {
                        match read_runner_status_blocking(out_dir) {
                            Ok(status) => status,
                            Err(err) => {
                                self.persist_startup_terminal(
                                    TerminalIntent::error(
                                        &session.id,
                                        "crash_recovery_status_invalid",
                                        format!("could not read runner status: {err}"),
                                    ),
                                    false,
                                )
                                .await?;
                                report.marked_error += 1;
                                continue;
                            }
                        }
                    }
                    _ => None,
                };
                let pid_alive = status
                    .as_ref()
                    .and_then(|status| status.runner_pid)
                    .map(pid_is_alive)
                    .unwrap_or(false);
                let status_age = status
                    .as_ref()
                    .and_then(|status| runner_status_age(status, SystemTime::now()));
                match decide_recovery(
                    session.provider,
                    status.as_ref(),
                    pid_alive,
                    status_age,
                    self.stale_threshold,
                    out_dir.is_some(),
                    expected_result,
                ) {
                    RecoveryDecision::FinalizeDone => {
                        if let Some(out_dir) = out_dir.as_deref() {
                            let result =
                                finalize_done_from_status(out_dir.to_path_buf(), status.as_ref())?;
                            self.persist_startup_terminal(
                                TerminalIntent::done(
                                    &session.id,
                                    result.model_id,
                                    result.text,
                                    result.out_dir,
                                ),
                                true,
                            )
                            .await?;
                            report.finalized += 1;
                        } else {
                            self.persist_startup_terminal(
                                TerminalIntent::error(
                                    &session.id,
                                    "crash_recovery_missing_out_dir",
                                    "done status could not be finalized because out_dir is missing"
                                        .to_string(),
                                ),
                                false,
                            )
                            .await?;
                            report.marked_error += 1;
                        }
                    }
                    RecoveryDecision::FinalizeError { kind, message } => {
                        self.persist_startup_terminal(
                            TerminalIntent::error(&session.id, kind, message),
                            false,
                        )
                        .await?;
                        report.finalized += 1;
                    }
                    RecoveryDecision::Defer {
                        not_before,
                        retry_mode,
                        next_model_attempt,
                    } => {
                        let observed_at = status
                            .as_ref()
                            .and_then(|value| value.updated_at.as_deref())
                            .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
                            .map(|value| value.with_timezone(&Utc))
                            .unwrap_or_else(Utc::now);
                        match crate::retry::validate_deferred(
                            &not_before,
                            &retry_mode,
                            next_model_attempt,
                            session.model_attempt,
                            self.max_model_attempts,
                            session.mini_retry_reconstructable,
                            observed_at,
                            self.retry_min,
                        ) {
                            Ok(validated) => {
                                self.registry.mark_deferred(
                                    &session.id,
                                    &validated.not_before,
                                    &validated.retry_mode,
                                    validated.next_model_attempt,
                                )?;
                                report.finalized += 1;
                            }
                            Err(message) => {
                                self.persist_startup_terminal(
                                    TerminalIntent::error(
                                        &session.id,
                                        "pro_downgrade_retry_rejected",
                                        message,
                                    ),
                                    false,
                                )
                                .await?;
                                report.marked_error += 1;
                            }
                        }
                    }
                    RecoveryDecision::ResumePolling => {
                        if let Some(out_dir) = out_dir {
                            // Fallback pid for the timeout-cleanup kill: the runner_pid we just read
                            // from status.json. `poll_until_terminal_then_cleanup` re-reads the freshest
                            // pid from status.json on timeout and only falls back to this one.
                            let runner_pid = status.as_ref().and_then(|status| status.runner_pid);
                            spawn_recovery_poll(
                                RecoveryPollRuntime {
                                    registry: self.registry.clone(),
                                    scheduler: self.scheduler.clone(),
                                    poll_interval: self.poll_interval,
                                    max_wait: self.max_wait,
                                    retry_min: self.retry_min,
                                    max_model_attempts: self.max_model_attempts,
                                    cancellations: self.cancellations.clone(),
                                    deferred_dispatch: self.deferred_dispatch.clone(),
                                    terminal_dispatch: self.terminal_dispatch.clone(),
                                    reaper: self.reaper.clone(),
                                },
                                session,
                                out_dir,
                                runner_pid,
                                expected_result,
                            );
                            report.resumed += 1;
                        } else {
                            self.persist_startup_terminal(
                                TerminalIntent::error(
                                    &session.id,
                                    "crash_recovery_missing_out_dir",
                                    "runner appeared resumable but out_dir is missing".to_string(),
                                ),
                                false,
                            )
                            .await?;
                            report.marked_error += 1;
                        }
                    }
                    RecoveryDecision::MarkError { kind, message } => {
                        self.persist_startup_terminal(
                            TerminalIntent::error(&session.id, kind, message),
                            false,
                        )
                        .await?;
                        report.marked_error += 1;
                    }
                }
            }
            cursor = Some(next_cursor);
        }
        Ok(report)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryDecision {
    FinalizeDone,
    FinalizeError {
        kind: String,
        message: String,
    },
    Defer {
        not_before: String,
        retry_mode: String,
        next_model_attempt: u32,
    },
    ResumePolling,
    MarkError {
        kind: String,
        message: String,
    },
}

pub fn decide_recovery(
    provider: ProviderKind,
    status: Option<&RunnerStatus>,
    pid_alive: bool,
    status_age: Option<Duration>,
    stale_threshold: Duration,
    has_out_dir: bool,
    expected: ExpectedResultContract,
) -> RecoveryDecision {
    if provider == ProviderKind::Nvidia {
        return RecoveryDecision::MarkError {
            kind: "crash_recovery_lost".to_string(),
            message: "running NVIDIA request cannot be reattached after daemon restart".to_string(),
        };
    }
    if !has_out_dir {
        return RecoveryDecision::MarkError {
            kind: "crash_recovery_missing_out_dir".to_string(),
            message: "running web session has no out_dir to inspect".to_string(),
        };
    }
    if let Some(status) = status {
        if status.is_terminal_done() {
            return if status.matches_expected_done_provenance(expected) {
                RecoveryDecision::FinalizeDone
            } else {
                RecoveryDecision::FinalizeError {
                    kind: "runner-provenance-invalid".to_string(),
                    message:
                        format!(
                            "runner done status did not match expected result_role={} activity_requirement={}",
                            expected.result_role, expected.activity_requirement
                        ),
                }
            };
        }
        if status.is_deferred() {
            if let Some(((not_before, retry_mode), next_model_attempt)) = status
                .not_before
                .clone()
                .zip(status.retry_mode.clone())
                .zip(status.next_model_attempt)
            {
                return RecoveryDecision::Defer {
                    not_before,
                    retry_mode,
                    next_model_attempt,
                };
            }
            return RecoveryDecision::FinalizeError {
                kind: "invalid-deferred-status".to_string(),
                message:
                    "runner deferred status omitted not_before, retry_mode, or next_model_attempt"
                        .to_string(),
            };
        }
        if status.is_terminal_error() {
            return RecoveryDecision::FinalizeError {
                kind: status.error_kind_or_status(),
                message: status.error_message_or_default(),
            };
        }
    }
    if pid_alive {
        return RecoveryDecision::ResumePolling;
    }
    if status_age
        .map(|age| age <= stale_threshold)
        .unwrap_or(false)
    {
        return RecoveryDecision::MarkError {
            kind: "crash_recovery_dead_runner".to_string(),
            message: "runner pid is not alive despite a recent non-terminal status".to_string(),
        };
    }
    RecoveryDecision::MarkError {
        kind: "crash_recovery_stale".to_string(),
        message: "runner status is stale or absent and runner pid is not alive".to_string(),
    }
}

#[cfg(unix)]
pub fn pid_is_alive(pid: u32) -> bool {
    Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

#[cfg(windows)]
pub fn pid_is_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    // SAFETY: OpenProcess returns either a null handle or an owned process
    // handle.  We do not dereference it and close every successful handle.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        CloseHandle(handle);
        true
    }
}

#[cfg(not(any(unix, windows)))]
pub fn pid_is_alive(_pid: u32) -> bool {
    false
}

pub fn runner_status_age(status: &RunnerStatus, now: SystemTime) -> Option<Duration> {
    let raw = status.updated_at.as_deref()?;
    let updated = parse_runner_time(raw)?;
    now.duration_since(updated).ok()
}

fn finalize_done_from_status(
    out_dir: PathBuf,
    status: Option<&RunnerStatus>,
) -> Result<ProviderRunResult, RecoveryError> {
    let text = std::fs::read_to_string(out_dir.join("reply.md"))?;
    Ok(ProviderRunResult {
        model_id: status.and_then(|status| status.model.clone()),
        text,
        out_dir: Some(out_dir.to_string_lossy().to_string()),
    })
}

async fn terminate_recovered_runner(out_dir: &Path) {
    while !terminate_runner_for_out_dir(out_dir).await {
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn finalize_recovery_cancellation(
    registry: &Registry,
    cancellations: &CancellationRegistry,
    terminal_dispatch: Option<&TerminalDispatch>,
    reaper: Option<&Reaper>,
    task_id: &str,
) {
    if let Some(reaper) = reaper {
        loop {
            if matches!(reaper.close_for_cancellation(task_id).await, Ok(true)) {
                break;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    let intent = TerminalIntent::cancelled(task_id);
    match persist_terminal_until_settled(registry, &intent, None).await {
        TerminalPersistence::Committed(_) => {
            if let Some(dispatch) = terminal_dispatch {
                dispatch(task_id, false);
            }
        }
        TerminalPersistence::Superseded(record) => {
            warn!(task_id, state = %record.state, "recovery cancellation lost a competing terminal transition");
        }
        TerminalPersistence::Missing => {
            error!(
                task_id,
                "recovery cancellation task disappeared before terminal persistence"
            );
        }
        TerminalPersistence::CancellationRequested => unreachable!(
            "cancel terminal persistence does not observe its already-fired cancellation token"
        ),
    }
    cancellations.remove(task_id);
}

fn spawn_recovery_poll(
    runtime: RecoveryPollRuntime,
    session: SessionRecord,
    out_dir: PathBuf,
    runner_pid: Option<u32>,
    expected_result: ExpectedResultContract,
) {
    let RecoveryPollRuntime {
        registry,
        scheduler,
        poll_interval,
        max_wait,
        retry_min,
        max_model_attempts,
        cancellations,
        deferred_dispatch,
        terminal_dispatch,
        reaper,
    } = runtime;
    let cancellation = cancellations.token_for(&session.id);
    tokio::spawn(async move {
        // PERMIT-RAII INVARIANT (Stage 0): the OwnedSemaphorePermit is held by this future for its
        // whole lifetime and released by RAII (`drop(permit)` below, or Drop on early return /
        // panic). It is NEVER moved into a detached cleanup task. The best-effort runner-kill on
        // timeout happens INSIDE `poll_until_terminal_then_cleanup` (awaited here while the permit
        // is still held), exactly as the normal dispatch path does it via `providers.run`.
        let permit = match tokio::select! {
            _ = cancellation.cancelled() => {
                terminate_recovered_runner(&out_dir).await;
                finalize_recovery_cancellation(
                    &registry,
                    &cancellations,
                    terminal_dispatch.as_ref(),
                    reaper.as_ref(),
                    &session.id,
                ).await;
                return;
            }
            permit = scheduler.acquire_for_provider(session.provider) => permit
        } {
            Ok(permit) => permit,
            Err(err) => {
                if cancellation.is_cancelled()
                    || registry
                        .get(&session.id)
                        .is_ok_and(|record| record.state == SessionState::Cancelling)
                {
                    terminate_recovered_runner(&out_dir).await;
                    finalize_recovery_cancellation(
                        &registry,
                        &cancellations,
                        terminal_dispatch.as_ref(),
                        reaper.as_ref(),
                        &session.id,
                    )
                    .await;
                    return;
                }
                let intent = TerminalIntent::error(
                    &session.id,
                    "crash_recovery_queue_acquire",
                    format!("failed to acquire queue permit for recovery poll: {err}"),
                );
                match persist_terminal_until_settled(&registry, &intent, Some(&cancellation)).await
                {
                    TerminalPersistence::Committed(_) => {
                        if let Some(dispatch) = terminal_dispatch.as_ref() {
                            dispatch(&session.id, false);
                        }
                    }
                    TerminalPersistence::Superseded(record)
                        if record.state == SessionState::Cancelling =>
                    {
                        terminate_recovered_runner(&out_dir).await;
                        finalize_recovery_cancellation(
                            &registry,
                            &cancellations,
                            terminal_dispatch.as_ref(),
                            reaper.as_ref(),
                            &session.id,
                        )
                        .await;
                        return;
                    }
                    TerminalPersistence::CancellationRequested => {
                        terminate_recovered_runner(&out_dir).await;
                        finalize_recovery_cancellation(
                            &registry,
                            &cancellations,
                            terminal_dispatch.as_ref(),
                            reaper.as_ref(),
                            &session.id,
                        )
                        .await;
                        return;
                    }
                    TerminalPersistence::Superseded(record) => {
                        warn!(task_id = %session.id, state = %record.state, "recovery queue error lost a competing terminal transition");
                    }
                    TerminalPersistence::Missing => {
                        error!(task_id = %session.id, "recovery queue error task disappeared");
                    }
                }
                cancellations.remove(&session.id);
                return;
            }
        };
        // RECOVERY PARITY: use the SAME timeout-cleanup semantics as the normal dispatch path so a
        // recovered web runner that times out also gets a best-effort runner kill — closing the
        // "terminal in DB but the browser maybe still alive" gap. Previously recovery used the bare
        // `poll_out_dir_until_terminal`, which marked the session terminal on timeout WITHOUT ever
        // SIGTERM-ing the still-detached recovered runner.
        let result = tokio::select! {
            _ = cancellation.cancelled() => {
                terminate_recovered_runner(&out_dir).await;
                drop(permit);
                finalize_recovery_cancellation(
                    &registry,
                    &cancellations,
                    terminal_dispatch.as_ref(),
                    reaper.as_ref(),
                    &session.id,
                ).await;
                return;
            }
            result = poll_until_terminal_then_cleanup(
                &out_dir,
                poll_interval,
                max_wait,
                runner_pid,
                expected_result,
            ) => result
        };
        if cancellation.is_cancelled()
            || registry
                .get(&session.id)
                .is_ok_and(|record| record.state == SessionState::Cancelling)
        {
            terminate_recovered_runner(&out_dir).await;
            drop(permit);
            finalize_recovery_cancellation(
                &registry,
                &cancellations,
                terminal_dispatch.as_ref(),
                reaper.as_ref(),
                &session.id,
            )
            .await;
            return;
        }
        let (intent, succeeded) = match result {
            Ok(ProviderRunResult {
                model_id,
                text,
                out_dir,
            }) => (
                TerminalIntent::done(&session.id, model_id, text, out_dir),
                true,
            ),
            Err(ProviderError::Deferred {
                not_before,
                retry_mode,
                next_model_attempt,
                reason,
            }) => {
                let message = match crate::retry::validate_deferred(
                    &not_before,
                    &retry_mode,
                    next_model_attempt,
                    session.model_attempt,
                    max_model_attempts,
                    session.mini_retry_reconstructable,
                    Utc::now(),
                    retry_min,
                ) {
                    Ok(validated) => match registry.mark_deferred(
                        &session.id,
                        &validated.not_before,
                        &validated.retry_mode,
                        validated.next_model_attempt,
                    ) {
                        Ok(deferred) => {
                            drop(permit);
                            if let Some(dispatch) = deferred_dispatch {
                                dispatch(deferred);
                            } else {
                                cancellations.remove(&session.id);
                            }
                            return;
                        }
                        Err(err) => format!("failed to persist validated deferred retry: {err}"),
                    },
                    Err(message) if message.is_empty() => reason,
                    Err(message) => message,
                };
                (
                    TerminalIntent::error(&session.id, "pro_downgrade_retry_rejected", message),
                    false,
                )
            }
            Err(err) => (
                TerminalIntent::error(&session.id, provider_error_kind(&err), err.to_string()),
                false,
            ),
        };

        drop(permit);
        match persist_terminal_until_settled(&registry, &intent, Some(&cancellation)).await {
            TerminalPersistence::Committed(_) => {
                if let Some(dispatch) = terminal_dispatch.as_ref() {
                    dispatch(&session.id, succeeded);
                }
            }
            TerminalPersistence::Superseded(record) if record.state == SessionState::Cancelling => {
                terminate_recovered_runner(&out_dir).await;
                finalize_recovery_cancellation(
                    &registry,
                    &cancellations,
                    terminal_dispatch.as_ref(),
                    reaper.as_ref(),
                    &session.id,
                )
                .await;
                return;
            }
            TerminalPersistence::CancellationRequested => {
                terminate_recovered_runner(&out_dir).await;
                finalize_recovery_cancellation(
                    &registry,
                    &cancellations,
                    terminal_dispatch.as_ref(),
                    reaper.as_ref(),
                    &session.id,
                )
                .await;
                return;
            }
            TerminalPersistence::Superseded(record) => {
                warn!(task_id = %session.id, state = %record.state, "recovered result lost a competing terminal transition");
            }
            TerminalPersistence::Missing => {
                error!(task_id = %session.id, "recovered result task disappeared before terminal persistence");
            }
        }
        cancellations.remove(&session.id);
    });
}

fn provider_error_kind(err: &ProviderError) -> &'static str {
    match err {
        ProviderError::NotImplemented(_) => "not_implemented",
        ProviderError::RouterStatus { .. } => "router_status",
        ProviderError::ModelConfig(_) => "model_config",
        ProviderError::Http(_) => "http",
        ProviderError::MissingText => "missing_text",
        ProviderError::Agent(_) => "agent",
        ProviderError::InvalidAttachment { .. } => "invalid_attachment",
        ProviderError::RunnerLaunch { .. } => "runner_launch",
        ProviderError::RunnerLaunchTimeout { .. } => "runner_launch_timeout",
        ProviderError::RunnerError { .. } => "runner_error",
        ProviderError::Deferred { .. } => "deferred",
        ProviderError::RunnerTimeout { .. } => "runner_timeout",
        ProviderError::Io(_) => "io",
        ProviderError::Toml(_) => "toml",
        ProviderError::Json(_) => "json",
    }
}

fn parse_runner_time(raw: &str) -> Option<SystemTime> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&Utc).into());
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S") {
        return Some(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc).into());
    }
    None
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::RecoveryManager;
    use super::{decide_recovery, pid_is_alive, RecoveryDecision};
    use crate::provider::chatgpt::RunnerStatus;
    use crate::provider::ProviderKind;
    #[cfg(unix)]
    use crate::queue::{QueueLane, Scheduler};
    #[cfg(unix)]
    use crate::registry::{NewSession, Registry};
    #[cfg(unix)]
    use crate::session::SessionState;
    use crate::session::{ActivityRequirement, ExpectedResultContract, ResultRole};
    #[cfg(unix)]
    use std::sync::Arc;
    use std::time::Duration;
    #[cfg(unix)]
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn pid_probe_recognizes_the_current_process() {
        assert!(pid_is_alive(std::process::id()));
    }

    #[cfg(unix)]
    fn spawn_marked_busy_loop(marker: &str) -> std::process::Child {
        let mut command = std::process::Command::new(if cfg!(windows) {
            "powershell.exe"
        } else {
            "sh"
        });
        if cfg!(windows) {
            command.args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "param([string]$marker) while($true){ Start-Sleep -Seconds 1 }",
                marker,
            ]);
        } else {
            command
                .arg("-c")
                .arg("while :; do sleep 1; done")
                .arg(marker);
        }
        command.spawn().expect("spawn marked busy-loop runner")
    }

    fn status(value: &str) -> RunnerStatus {
        let terminal_done = value == "done";
        RunnerStatus {
            status: value.to_string(),
            updated_at: Some("2026-06-18T13:26:00".to_string()),
            out_dir: None,
            reply: None,
            downloads: None,
            result_objects: None,
            assistant_turn_id: None,
            app_binding: None,
            runner_pid: Some(123),
            cleanup_complete: Some(true),
            runner_python: None,
            model: None,
            result_role: terminal_done.then(|| "final".to_string()),
            activity_verified: terminal_done.then_some(true),
            activity_duration_seconds: terminal_done.then_some(61.0),
            research_result: terminal_done.then(|| "complete".to_string()),
            provenance: terminal_done.then(|| "pro_verified".to_string()),
            artifact: None,
            artifact_warning: None,
            report_sha256: None,
            requested_model_profile: None,
            effective_model_profile: None,
            model_fallback: None,
            model_fallback_reason: None,
            route_retry_count: None,
            route_diagnostic_label: None,
            execution_phase: Some("published".to_string()),
            workflow_schema_version: Some(1),
            artifacts_verified: Some(true),
            answer_sha256: Some("0".repeat(64)),
            artifact_manifest: Some("artifact-manifest.json".to_string()),
            error_kind: None,
            error: None,
            message: None,
            answer_chars: None,
            keep_open: None,
            conversation_url: None,
            conversation_title: None,
            conversation_verified: None,
            submitted: None,
            not_before: None,
            retry_mode: None,
            next_model_attempt: None,
            implementation_artifact: None,
            retry: None,
        }
    }

    fn final_expectation() -> ExpectedResultContract {
        ExpectedResultContract {
            result_role: ResultRole::Final,
            activity_requirement: ActivityRequirement::ProThinking,
        }
    }

    fn connector_expectation() -> ExpectedResultContract {
        ExpectedResultContract {
            result_role: ResultRole::ConnectorIntermediate,
            activity_requirement: ActivityRequirement::NotRequired,
        }
    }

    #[test]
    fn recovery_finalizes_terminal_web_statuses() {
        assert_eq!(
            decide_recovery(
                ProviderKind::Chatgpt,
                Some(&status("done")),
                false,
                Some(Duration::from_secs(10_000)),
                Duration::from_secs(1),
                true,
                final_expectation(),
            ),
            RecoveryDecision::FinalizeDone
        );

        let mut extra_high_fallback = status("done");
        extra_high_fallback.activity_verified = Some(true);
        extra_high_fallback.requested_model_profile = Some("chatgpt-pro".to_string());
        extra_high_fallback.effective_model_profile = Some("chatgpt-thinking-max".to_string());
        extra_high_fallback.model_fallback = Some(true);
        extra_high_fallback.model_fallback_reason = Some("model-route-mismatch".to_string());
        assert_eq!(
            decide_recovery(
                ProviderKind::Chatgpt,
                Some(&extra_high_fallback),
                false,
                Some(Duration::from_secs(1)),
                Duration::from_secs(60),
                true,
                final_expectation(),
            ),
            RecoveryDecision::FinalizeDone
        );

        let mut intermediate = status("done");
        intermediate.result_role = Some("connector-intermediate".to_string());
        intermediate.activity_verified = Some(false);
        assert!(matches!(
            decide_recovery(
                ProviderKind::Chatgpt,
                Some(&intermediate),
                false,
                Some(Duration::from_secs(1)),
                Duration::from_secs(60),
                true,
                final_expectation(),
            ),
            RecoveryDecision::FinalizeError { ref kind, .. }
                if kind == "runner-provenance-invalid"
        ));
        assert_eq!(
            decide_recovery(
                ProviderKind::Chatgpt,
                Some(&intermediate),
                false,
                Some(Duration::from_secs(1)),
                Duration::from_secs(60),
                true,
                connector_expectation(),
            ),
            RecoveryDecision::FinalizeDone
        );

        let mut failed = status("error");
        failed.error_kind = Some("runner_failed".to_string());
        failed.error = Some("boom".to_string());
        assert_eq!(
            decide_recovery(
                ProviderKind::Chatgpt,
                Some(&failed),
                false,
                Some(Duration::from_secs(1)),
                Duration::from_secs(60),
                true,
                final_expectation(),
            ),
            RecoveryDecision::FinalizeError {
                kind: "runner_failed".to_string(),
                message: "boom".to_string(),
            }
        );
    }

    #[test]
    fn recovery_preserves_runner_deferred_retry_contract() {
        let mut deferred = status("deferred");
        deferred.not_before = Some("2026-07-10T12:00:00Z".to_string());
        deferred.retry_mode = Some("atlas_mini".to_string());
        deferred.next_model_attempt = Some(2);
        assert_eq!(
            decide_recovery(
                ProviderKind::Chatgpt,
                Some(&deferred),
                false,
                Some(Duration::from_secs(1)),
                Duration::from_secs(30),
                true,
                final_expectation(),
            ),
            RecoveryDecision::Defer {
                not_before: "2026-07-10T12:00:00Z".to_string(),
                retry_mode: "atlas_mini".to_string(),
                next_model_attempt: 2,
            }
        );
    }

    #[test]
    fn recovery_resumes_live_web_runner_and_marks_stale_dead_runner() {
        assert_eq!(
            decide_recovery(
                ProviderKind::Chatgpt,
                Some(&status("waiting")),
                true,
                Some(Duration::from_secs(10_000)),
                Duration::from_secs(60),
                true,
                final_expectation(),
            ),
            RecoveryDecision::ResumePolling
        );
        assert_eq!(
            decide_recovery(
                ProviderKind::Chatgpt,
                Some(&status("waiting")),
                false,
                Some(Duration::from_secs(10_000)),
                Duration::from_secs(60),
                true,
                final_expectation(),
            ),
            RecoveryDecision::MarkError {
                kind: "crash_recovery_stale".to_string(),
                message: "runner status is stale or absent and runner pid is not alive".to_string(),
            }
        );
    }

    #[test]
    fn recovery_marks_nvidia_running_request_lost() {
        assert_eq!(
            decide_recovery(
                ProviderKind::Nvidia,
                None,
                false,
                None,
                Duration::from_secs(60),
                false,
                ExpectedResultContract::for_submission(ProviderKind::Nvidia, None),
            ),
            RecoveryDecision::MarkError {
                kind: "crash_recovery_lost".to_string(),
                message: "running NVIDIA request cannot be reattached after daemon restart"
                    .to_string(),
            }
        );
    }

    #[cfg(unix)]
    fn live_runner_status(pid: u32, out_dir_marker: &str) -> RunnerStatus {
        // A non-terminal status with a recent timestamp and the live runner pid, so recovery
        // decides ResumePolling and the poll then times out (status never goes terminal).
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_secs();
        let mut s = status("waiting");
        s.updated_at = Some(
            chrono::DateTime::<chrono::Utc>::from_timestamp(now as i64, 0)
                .expect("valid timestamp")
                .format("%Y-%m-%dT%H:%M:%S")
                .to_string(),
        );
        s.runner_pid = Some(pid);
        s.out_dir = Some(out_dir_marker.to_string());
        s
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn recovered_web_runner_timeout_attempts_best_effort_runner_kill_and_releases_permit() {
        // L0(c) — recovery PARITY: a recovered web runner that times out must get the SAME
        // best-effort runner kill as the normal dispatch path (closing the "terminal in DB but
        // browser maybe still alive" gap), and the queue permit must be RAII-released (never moved
        // into a detached cleanup task). We spawn a live process whose argv matches our runner
        // identity check, register a Running web session pointing at a status.json that carries its
        // pid and never reaches terminal, run reconcile_startup (which resumes polling under a tiny
        // max_wait), and assert (1) the process is SIGTERM'd by the parity cleanup and (2) the web
        // permit is back to full once the poll task finishes.

        // Unique out_dir whose tail is the runner-script name so the spawned process cmdline
        // satisfies BOTH identity predicates (unique marker + "cli.ts" runner signature).
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let out_dir = std::env::temp_dir().join(format!("webai-recovery-parity-{nanos}"));
        std::fs::create_dir_all(&out_dir).expect("create out dir");
        // The marker passed to the kill identity check is the out_dir string; make the live
        // process argv contain `<out_dir>/cli.ts` so it both references the marker and looks like
        // our node runner.
        let cmdline_marker = format!("{}/cli.ts", out_dir.display());
        let mut child = spawn_marked_busy_loop(&cmdline_marker);
        let pid = child.id();

        // Status.json: non-terminal, recent, carries the live pid. Never goes terminal → timeout.
        let status = live_runner_status(pid, &out_dir.to_string_lossy());
        std::fs::write(
            out_dir.join("status.json"),
            serde_json::to_string(&status).expect("serialize status"),
        )
        .expect("write status.json");

        let registry = Arc::new(Registry::in_memory().expect("in-memory registry"));
        let created = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: Some("gpt".to_string()),
                prompt: "recovered".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .expect("create session");
        registry.mark_running(&created.id).expect("mark running");
        registry
            .set_out_dir(&created.id, out_dir.to_string_lossy().to_string())
            .expect("set out_dir");
        // The recovered poll's first terminal write rolls back before COMMIT. The poll task must
        // retain ownership after releasing its permit and retry to a durable Error state.
        registry.inject_transition_failure_before_commit();

        let scheduler = Scheduler::new(1, 1);
        assert_eq!(scheduler.available_permits(QueueLane::Web), 1);

        let manager = RecoveryManager::new(
            registry.clone(),
            scheduler.clone(),
            Duration::from_millis(20),  // poll_interval
            Duration::from_millis(250), // max_wait -> the recovered poll will time out
            Duration::from_secs(600),   // stale_threshold (irrelevant; pid is alive)
        );

        let report = manager.reconcile_startup().await.expect("reconcile");
        assert_eq!(
            report.resumed, 1,
            "live recovered runner must resume polling"
        );

        // PARITY ASSERTION: after the recovered poll times out, the best-effort runner kill must
        // SIGTERM our marked process. Poll for its exit.
        let mut killed = false;
        for _ in 0..100 {
            if child.try_wait().ok().flatten().is_some() {
                killed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if !killed {
            let _ = child.kill();
            let _ = child.wait();
        }
        assert!(
            killed,
            "recovered-runner timeout must attempt a best-effort kill (parity with normal path)"
        );

        // PERMIT-RAII ASSERTION: the permit held by the recovery poll task must be released. Poll
        // until available_permits is back to full (the task drops the permit by RAII after marking
        // the session terminal — it is never moved into a detached cleanup task).
        let mut released = false;
        for _ in 0..100 {
            if scheduler.available_permits(QueueLane::Web) == 1 {
                released = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            released,
            "recovery poll must RAII-release the web permit after a recovered-runner timeout"
        );
        let mut terminal = None;
        for _ in 0..100 {
            let state = registry.get(&created.id).unwrap().state;
            if state.is_terminal() {
                terminal = Some(state);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            terminal,
            Some(SessionState::Error),
            "recovery poll must retry a failed terminal transaction instead of stranding Running"
        );

        let _ = std::fs::remove_dir_all(&out_dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resumed_runner_deferred_status_uses_normal_retry_state_machine() {
        use chrono::Utc;

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let out_dir = std::env::temp_dir().join(format!("webai-recovery-deferred-{nanos}"));
        std::fs::create_dir_all(&out_dir).unwrap();
        let marker = format!("{}/cli.ts", out_dir.display());
        let mut child = spawn_marked_busy_loop(&marker);
        let waiting = live_runner_status(child.id(), &out_dir.to_string_lossy());
        std::fs::write(
            out_dir.join("status.json"),
            serde_json::to_vec(&waiting).unwrap(),
        )
        .unwrap();

        let registry = Arc::new(Registry::in_memory().unwrap());
        let created = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: Some("chatgpt-pro".to_string()),
                prompt: "recover deferred".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        registry.mark_running(&created.id).unwrap();
        registry
            .set_out_dir(&created.id, out_dir.to_string_lossy().to_string())
            .unwrap();
        let scheduler = Scheduler::new(1, 1);
        let manager = RecoveryManager::new(
            registry.clone(),
            scheduler.clone(),
            Duration::from_millis(20),
            Duration::from_secs(5),
            Duration::from_secs(600),
        );
        assert_eq!(manager.reconcile_startup().await.unwrap().resumed, 1);

        let observed = Utc::now();
        let mut deferred = waiting;
        deferred.status = "deferred".to_string();
        deferred.updated_at = Some(observed.to_rfc3339());
        deferred.not_before = Some((observed + chrono::Duration::seconds(610)).to_rfc3339());
        deferred.retry_mode = Some("atlas_mini".to_string());
        deferred.next_model_attempt = Some(2);
        let next = out_dir.join("status.next.json");
        std::fs::write(&next, serde_json::to_vec(&deferred).unwrap()).unwrap();
        std::fs::rename(next, out_dir.join("status.json")).unwrap();

        for _ in 0..200 {
            if registry.get(&created.id).unwrap().state == SessionState::Deferred {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let recovered = registry.get(&created.id).unwrap();
        assert_eq!(recovered.state, SessionState::Deferred);
        assert_eq!(recovered.model_attempt, 2);
        assert_eq!(scheduler.available_permits(QueueLane::Web), 1);

        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(out_dir);
    }
}
