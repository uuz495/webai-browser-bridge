#![cfg_attr(windows, allow(clippy::result_large_err))]
use crate::audit;
use crate::auth::{wire, OperatorCredential, ServiceCredential};
use crate::cancel::{CancellationRegistry, TaskCancellation};
use crate::config::AppConfig;
use crate::downloads::DownloadsClassifier;
use crate::lease::{
    mint_lease, CapabilityError, LeaseTransition, LeaseVerifier, ParsedIntent, TaskCapability,
    TestLeaseIssuer, VerifiedLease,
};
use crate::provider::chatgpt::{
    read_runner_status, ChatGptProvider, RunnerAppBindingEvidence, RunnerResultObject, RunnerStatus,
};
use crate::provider::gemini::GeminiProvider;
use crate::provider::nvidia::{NvidiaModelStore, NvidiaProvider, NvidiaProviderOptions};
use crate::provider::{
    Provider, ProviderError, ProviderKind, ProviderRunRequest, ProviderRunResult,
};
use crate::queue::Scheduler;
use crate::reaper::{
    compute_tab_deadline_rfc3339, OrphanTabSweepReport, ReapSweepReport, Reaper, ReaperError,
    TabSweepReport,
};
use crate::recovery::{RecoveryManager, RecoveryReport};
use crate::registry::{
    FollowupReject, IdempotentSessionCreate, NewSession, RecoveryCursor, Registry, RegistryError,
    RECOVERY_PAGE_SIZE,
};
use crate::session::{ResultRole, SessionRecord, SessionState, TabState, TaskOutcome};
use crate::terminal::{persist_terminal_until_settled, TerminalIntent, TerminalPersistence};
use crate::workflow::orchestrate::implement_lease_request;
use crate::workflow::{
    MachineError, Verdict, WorkflowLeaseVerifier, WorkflowMachine, WorkflowRecord,
    WorkflowRegistry, WorkflowStore,
};
use crate::DispatchError;
use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{from_fn_with_state, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, SecondsFormat, Utc};
use metrics::{counter, describe_counter, describe_gauge, gauge};
use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle, PrometheusRecorder};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing::{error, info, info_span, warn, Instrument};
use uuid::Uuid;

/// Best-effort budget for post-timeout tab cleanup (`reaper.confirm_done`), which runs AFTER
/// the web-lane permit is released. The reaper's CDP HTTP calls each carry a 5s timeout, but
/// `confirm_done` also does synchronous filesystem archiving and may close several tabs.
/// NOTE: `tokio::time::timeout` only bounds the cleanup's *cooperative* awaits (e.g. the CDP
/// futures that yield); it cannot preempt a synchronous archive call that is actively blocking
/// a worker thread until that future next yields. Since the permit is already released before
/// this runs, an overrun is a possible runtime-thread stall, NOT a queue-capacity leak; the
/// retention/tab sweep is the backstop. A true hard bound would need `spawn_blocking` for the
/// archive work inside `confirm_done` (left as a follow-up; out of scope for the leak fix).
const POST_TIMEOUT_CLEANUP_BUDGET: Duration = Duration::from_secs(30);
const MARK_RUNNING_MAX_ATTEMPTS: usize = 3;
#[cfg(not(test))]
const MARK_RUNNING_RETRY_DELAY: Duration = Duration::from_millis(250);
#[cfg(test)]
const MARK_RUNNING_RETRY_DELAY: Duration = Duration::from_millis(10);

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<AppConfig>,
    pub registry: Arc<Registry>,
    audit: audit::AuditLog,
    scheduler: Scheduler,
    providers: Arc<ProviderSet>,
    operator_token: Option<Arc<str>>,
    service_token: Arc<str>,
    signing_key: Arc<[u8]>,
    lease_verifier: Arc<dyn LeaseVerifier>,
    /// Live workflow registry, present only when `config.workflow.enforce` is on. It keys
    /// workflow state per `workflow_id` (`state-<id>.json`) so multiple plans are active at
    /// once, and resolves a machine BY id. The same `Arc` is shared with the
    /// `WorkflowLeaseVerifier` (which resolves + reads the machine for `lease.workflow_id`)
    /// and with the operator-authenticated driver endpoints (which advance it). `None` on
    /// the default cooperative path.
    workflow_registry: Option<Arc<WorkflowRegistry>>,
    reaper: Reaper,
    downloads: DownloadsClassifier,
    maintenance: Arc<Mutex<MaintenanceSnapshot>>,
    dispatch: Arc<Mutex<DispatchSnapshot>>,
    /// Per-`AppState` Prometheus recorder + render handle for the daemon-only `/metrics`
    /// endpoint. We deliberately use a LOCAL recorder (built via `build_recorder()`, NOT
    /// installed globally and NOT given an HTTP listener) rather than the global recorder
    /// because (a) the daemon never wants a second listener/port — `/metrics` is rendered
    /// into the EXISTING loopback router — and (b) tests construct many `AppState`s in one
    /// process, so a global recorder would cross-contaminate counters between tests. Every
    /// emit and the render itself run inside `metrics::with_local_recorder(&*self.metrics, ..)`
    /// over a SYNCHRONOUS closure, so the thread-local recorder guard never spans an `.await`.
    metrics: Arc<MetricsState>,
    cancellations: CancellationRegistry,
    /// Test-only fault injector: when set, `run_session_body` panics at the point
    /// where the provider would run — i.e. WHILE the queue permit is held — so the
    /// panic-observability/permit-RAII path can be exercised without a real
    /// provider. Compiled out of production builds entirely.
    #[cfg(test)]
    panic_in_run: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(test)]
    provider_run_attempts: Arc<std::sync::atomic::AtomicUsize>,
}

impl AppState {
    pub fn bootstrap(config: AppConfig) -> Result<Self, DispatchError> {
        config.validate_retention_config()?;
        config.validate_runner_preflight()?;
        config.ensure_storage_dirs()?;
        let audit_log = audit::AuditLog::for_registry(
            &config.storage.db_path,
            config.retention.audit_log_max_bytes,
            config.retention.audit_log_keep_files,
        );
        match audit_log.recover() {
            Ok(report) if report.changed() => info!(
                recreated_live = report.recreated_live,
                archived_partial_live = report.archived_partial_live,
                archived_oversized_live = report.archived_oversized_live,
                pruned_archives = report.pruned_archives,
                "recovered Core audit log rotation state"
            ),
            Ok(_) => {}
            Err(error) => {
                warn!(%error, "Core audit log recovery failed; task audit writes remain best-effort")
            }
        }
        let operator_token = config.load_operator_token()?.map(Arc::<str>::from);
        let service_token = Arc::<str>::from(config.load_or_create_service_token()?);
        let signing_key = Arc::<[u8]>::from(config.load_or_create_signing_key()?);
        // Lease-verification mode (S6 cutover toggle). Default (enforce=false): the
        // cooperative `TestLeaseIssuer` — MAC + audience + single-use, bar-raising +
        // audit only (D8). Enforce=true: bind every transition lease to the live
        // workflow record under `workflow.dir`. The registry keys state per `workflow_id`
        // and migrates any legacy single-active `state.json` on open. We do NOT fail
        // closed on "no workflow" anymore — the registry may legitimately be empty; each
        // lease still fails closed per-id ("unknown workflow") when its `state-<id>.json`
        // is absent. The registry `Arc` is shared with the verifier (which resolves the
        // machine by `lease.workflow_id`) and the operator driver endpoints.
        let (lease_verifier, workflow_registry): (Arc<dyn LeaseVerifier>, _) =
            if config.workflow.enforce {
                let store = Arc::new(
                    WorkflowStore::open(config.workflow.dir.clone())
                        .map_err(|e| DispatchError::WorkflowBootstrap(e.to_string()))?,
                );
                let registry = Arc::new(
                    WorkflowRegistry::open(store)
                        .map_err(|e| DispatchError::WorkflowBootstrap(e.to_string()))?,
                );
                let verifier: Arc<dyn LeaseVerifier> = Arc::new(WorkflowLeaseVerifier::new(
                    signing_key.clone(),
                    registry.clone(),
                ));
                (verifier, Some(registry))
            } else {
                (Arc::new(TestLeaseIssuer::new(signing_key.clone())), None)
            };
        let registry = Arc::new(Registry::open_with_audit(
            &config.storage.db_path,
            audit_log.clone(),
        )?);
        let submit_marker = config
            .storage
            .runtime_dir
            .parent()
            .unwrap_or(&config.storage.runtime_dir)
            .join("last-chatgpt-submit.json");
        let scheduler = Scheduler::with_backlog_spacing_and_marker(
            config.limits.active_web,
            config.limits.active_nvidia,
            Duration::from_secs(config.queue.backlog_spacing_seconds),
            Some(submit_marker),
        );
        let providers = Arc::new(ProviderSet::new(&config).with_registry(registry.clone()));
        let reaper = Reaper::new(registry.clone(), &config);
        let downloads = DownloadsClassifier::with_registry(
            config.storage.downloads_dir.clone(),
            config.storage.archive_dir.clone(),
            registry.clone(),
        );
        Ok(Self {
            config: Arc::new(config),
            registry,
            audit: audit_log,
            scheduler,
            providers,
            operator_token,
            service_token,
            signing_key,
            lease_verifier,
            workflow_registry,
            reaper,
            downloads,
            maintenance: Arc::new(Mutex::new(MaintenanceSnapshot::default())),
            dispatch: Arc::new(Mutex::new(DispatchSnapshot::default())),
            metrics: Arc::new(MetricsState::new()),
            cancellations: CancellationRegistry::default(),
            #[cfg(test)]
            panic_in_run: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            #[cfg(test)]
            provider_run_attempts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        })
    }

    pub async fn recover_running_sessions(
        &self,
    ) -> Result<RecoveryReport, crate::recovery::RecoveryError> {
        let deferred_state = self.clone();
        let terminal_state = self.clone();
        RecoveryManager::new(
            self.registry.clone(),
            self.scheduler.clone(),
            Duration::from_secs(self.config.providers.chatgpt_poll_seconds.max(1)),
            Duration::from_secs(
                self.config
                    .providers
                    .chatgpt_max_wait_minutes
                    .max(1)
                    .saturating_mul(60),
            ),
            Duration::from_secs(
                self.config
                    .retention
                    .recovery_stale_minutes
                    .max(1)
                    .saturating_mul(60),
            ),
        )
        .with_runtime(
            Duration::from_secs(self.config.providers.chatgpt_retry_min_seconds.max(600)),
            self.config
                .providers
                .chatgpt_runner_max_model_retries
                .max(1),
            self.cancellations.clone(),
            Arc::new(move |session| deferred_state.schedule_deferred(session)),
            Arc::new(move |task_id, succeeded| {
                finish_auto_workflow(&terminal_state, task_id, succeeded)
            }),
            self.reaper.clone(),
        )
        .reconcile_startup()
        .await
    }

    /// Rebuild in-memory queue waiters after restart and finish interrupted cancellations. Queued,
    /// Deferred, and Cancelling are durable states; a fresh scheduler owns no pre-restart permits,
    /// so recreating their lightweight workers is safe before the HTTP listener accepts new work.
    pub fn recover_pending_sessions(&self) -> Result<usize, RegistryError> {
        let mut count = 0usize;
        for state in [
            SessionState::Queued,
            SessionState::Deferred,
            SessionState::Cancelling,
        ] {
            let mut cursor: Option<RecoveryCursor> = None;
            loop {
                let page =
                    self.registry
                        .list_recovery_page(state, cursor.as_ref(), RECOVERY_PAGE_SIZE)?;
                let Some(last) = page.last() else {
                    break;
                };
                let next_cursor = RecoveryCursor::from_record(state, last);
                count = count.saturating_add(page.len());
                for session in page {
                    match state {
                        SessionState::Queued => self.spawn_session(session, None),
                        SessionState::Deferred => self.schedule_deferred(session),
                        SessionState::Cancelling => self.resume_cancellation(session),
                        _ => unreachable!("recovery state list is fixed above"),
                    }
                }
                cursor = Some(next_cursor);
            }
        }
        Ok(count)
    }

    pub fn recover_archive_outbox(&self) -> Result<usize, ReaperError> {
        self.reaper.recover_archive_outbox()
    }

    /// Phase 1 / Pro #4 — auto-reconcile workflows wedged in an in-flight running phase whose task
    /// has died (terminal-error or missing from the registry). The WORKFLOW-layer analog of
    /// `recover_running_sessions`: a failed/vanished plan-review or stage task otherwise leaves the
    /// workflow stuck forever in `plan_review_running` / `stage_*_running` with no verdict possible.
    /// For each such workflow this calls `abandon_in_flight` (un-wedge → Draft/StageReady), audited.
    /// Idempotent + race-safe: `abandon_in_flight` re-validates the phase under lock, so a workflow
    /// that advanced (task completed + verdict recorded) between the `list()` snapshot and the call is
    /// a no-op. A still-running task, or a terminal-DONE task whose verdict is merely pending, is LEFT
    /// alone. Returns the number of workflows abandoned; a no-op when enforcement is off.
    pub fn reconcile_workflows(&self) -> usize {
        let Some(registry) = self.workflow_registry.as_ref() else {
            return 0;
        };
        let records = match registry.list() {
            Ok(records) => records,
            Err(_) => return 0,
        };
        let mut reconciled = 0usize;
        for record in records {
            let (kind, task_id) = match &record.phase {
                crate::workflow::Phase::PlanReviewRunning { task_id, .. } => {
                    ("plan_review", task_id.clone())
                }
                crate::workflow::Phase::StageImplRunning { task_id, .. } => {
                    ("stage_impl", task_id.clone())
                }
                crate::workflow::Phase::StageReviewRunning { task_id, .. } => {
                    ("stage_review", task_id.clone())
                }
                _ => continue,
            };
            let task = match self.registry.get(&task_id) {
                Ok(task) => Some(task),
                // A genuine not-found row → the task vanished → the workflow can never get a verdict.
                Err(crate::registry::RegistryError::NotFound(_)) => None,
                // Any OTHER error (I/O, lock, serialization, ...) is NOT evidence the task is gone;
                // skip this workflow rather than abandon it on a transient lookup failure.
                Err(_) => continue,
            };
            if record.workflow_id.starts_with(AUTO_WORKFLOW_PREFIX) && kind == "stage_impl" {
                let succeeded = match task.as_ref().and_then(SessionRecord::terminal_outcome) {
                    Some(TaskOutcome::Success) => true,
                    Some(TaskOutcome::Error | TaskOutcome::Cancelled) => false,
                    None if task.as_ref().is_none_or(|task| task.state.is_terminal()) => false,
                    None => continue,
                };
                let machine = match registry.get_existing(&record.workflow_id) {
                    Ok(Some(machine)) => machine,
                    _ => continue,
                };
                if machine
                    .complete_auto_implement(&task_id, succeeded)
                    .unwrap_or(false)
                {
                    let _ = registry.archive(&record.workflow_id);
                    reconciled += 1;
                }
                continue;
            }
            let task_state = task.as_ref().map(|task| task.state);
            let task_outcome = task.as_ref().and_then(SessionRecord::terminal_outcome);
            let Some(reason) = decide_workflow_reconcile(kind, task_state, task_outcome) else {
                continue;
            };
            let machine = match registry.get_existing(&record.workflow_id) {
                Ok(Some(machine)) => machine,
                _ => continue,
            };
            // Task-id-conditional, atomic abandon (closes the stale-snapshot race): abandons only if
            // the CURRENT phase still names `task_id` captured from the `list()` snapshot, so a
            // workflow that advanced to a NEW in-flight task in the meantime is never clobbered.
            if machine
                .abandon_in_flight_if_task(&task_id, &reason)
                .unwrap_or(false)
            {
                reconciled += 1;
            }
        }
        reconciled
    }

    pub fn spawn_maintenance_tasks(&self) {
        let state = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(
                state.config.retention.sweep_interval_seconds.max(1),
            ));
            loop {
                interval.tick().await;
                state.run_maintenance_tick().await;
            }
        });
    }

    async fn run_maintenance_tick(&self) {
        let started_at = SystemTime::now();
        let started_instant = Instant::now();
        update_maintenance_snapshot(&self.maintenance, |snapshot| {
            snapshot.last_started_at = Some(rfc3339(started_at));
            snapshot.last_error = None;
        });

        // Phase 1 / Pro #4: each maintenance tick, auto-reconcile any workflow wedged on a dead
        // in-flight task (terminal-error/missing) — the runtime analog of the startup reconcile.
        let _ = self.reconcile_workflows();

        if let Some(registry) = self.workflow_registry.as_ref() {
            if let Err(err) = registry.archive_reclaimable(Duration::from_secs(24 * 60 * 60)) {
                warn!(error = %err, "workflow archive sweep failed");
            }
        }

        let mut errors = Vec::new();
        let mut downloads_ok = false;
        let mut tab_selected = 0usize;
        let mut tab_closed = 0usize;
        let mut orphan_ours_to_close = 0usize;
        let mut orphan_unknown_reported = 0usize;
        let mut orphan_closed = 0usize;
        let mut retention_selected = 0usize;
        let mut retention_reaped = 0usize;

        if let Err(err) = self.reaper.recover_archive_outbox() {
            error!(error = %err, "archive outbox recovery failed");
            errors.push(format!("archive_outbox: {err}"));
        }

        let downloads = self.downloads.clone();
        match tokio::spawn(async move {
            downloads
                .try_classify_once()
                .map(|_| ())
                .map_err(|err| err.to_string())
        })
        .await
        {
            Ok(Ok(())) => downloads_ok = true,
            Ok(Err(err)) => {
                error!(error = %err, "downloads classifier sweep failed");
                errors.push(format!("downloads: {err}"));
            }
            Err(err) => {
                error!(error = %err, "downloads classifier sweep panicked or was cancelled");
                errors.push(format!("downloads panic/cancel: {err}"));
            }
        }

        let reaper = self.reaper.clone();
        match tokio::spawn(async move {
            reaper
                .sweep_tabs()
                .await
                .map(|report| {
                    let closed = report
                        .reports
                        .iter()
                        .filter(|item| item.closed_owned_tab)
                        .count();
                    (report.selected, closed)
                })
                .map_err(|err| err.to_string())
        })
        .await
        {
            Ok(Ok((selected, closed))) => {
                tab_selected = selected;
                tab_closed = closed;
            }
            Ok(Err(err)) => {
                error!(error = %err, "tab reclaim sweep failed");
                errors.push(format!("tabs: {err}"));
            }
            Err(err) => {
                error!(error = %err, "tab reclaim sweep panicked or was cancelled");
                errors.push(format!("tabs panic/cancel: {err}"));
            }
        }

        if self.config.retention.orphan_tab_sweep_enabled {
            let reaper = self.reaper.clone();
            match tokio::spawn(async move {
                reaper
                    .sweep_orphan_tabs()
                    .await
                    .map(|report| {
                        let closed = report
                            .reports
                            .iter()
                            .filter(|item| item.closed_owned_tab)
                            .count();
                        (report.ours_to_close, report.unknown_reported, closed)
                    })
                    .map_err(|err| err.to_string())
            })
            .await
            {
                Ok(Ok((ours_to_close, unknown_reported, closed))) => {
                    orphan_ours_to_close = ours_to_close;
                    orphan_unknown_reported = unknown_reported;
                    orphan_closed = closed;
                }
                Ok(Err(err)) => {
                    error!(error = %err, "orphan-tab sweep failed");
                    errors.push(format!("orphan_tabs: {err}"));
                }
                Err(err) => {
                    error!(error = %err, "orphan-tab sweep panicked or was cancelled");
                    errors.push(format!("orphan_tabs panic/cancel: {err}"));
                }
            }
        }

        let reaper = self.reaper.clone();
        match tokio::spawn(async move {
            reaper
                .sweep_retention()
                .await
                .map(|report| {
                    let reaped = report
                        .reports
                        .iter()
                        .filter(|item| item.archived || item.closed_owned_tab)
                        .count();
                    (report.selected, reaped)
                })
                .map_err(|err| err.to_string())
        })
        .await
        {
            Ok(Ok((selected, reaped))) => {
                retention_selected = selected;
                retention_reaped = reaped;
            }
            Ok(Err(err)) => {
                error!(error = %err, "retention reap sweep failed");
                errors.push(format!("retention: {err}"));
            }
            Err(err) => {
                error!(error = %err, "retention reap sweep panicked or was cancelled");
                errors.push(format!("retention panic/cancel: {err}"));
            }
        }

        let duration_ms = started_instant
            .elapsed()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        let last_error = if errors.is_empty() {
            None
        } else {
            Some(errors.join("; "))
        };
        update_maintenance_snapshot(&self.maintenance, |snapshot| {
            snapshot.last_completed_at = Some(rfc3339(SystemTime::now()));
            snapshot.last_duration_ms = Some(duration_ms);
            snapshot.last_error = last_error.clone();
            snapshot.downloads_ok = downloads_ok;
            snapshot.tab_reclaim_selected = tab_selected;
            snapshot.tab_reclaim_closed = tab_closed;
            snapshot.orphan_tabs_ours_to_close = orphan_ours_to_close;
            snapshot.orphan_tabs_unknown_reported = orphan_unknown_reported;
            snapshot.orphan_tabs_closed = orphan_closed;
            snapshot.retention_reap_selected = retention_selected;
            snapshot.retention_reaped = retention_reaped;
        });

        info!(
            duration_ms,
            downloads_ok,
            tab_selected,
            tab_closed,
            orphan_ours = orphan_ours_to_close,
            orphan_unknown = orphan_unknown_reported,
            orphan_closed,
            retention_selected,
            retention_reaped,
            errors = last_error.as_deref().unwrap_or("none"),
            "maintenance sweep completed"
        );
    }

    fn spawn_session(&self, session: SessionRecord, intent: Option<String>) {
        let state = self.clone();
        let cancellation = state.cancellations.token_for(&session.id);
        update_dispatch_snapshot(&state.dispatch, |d| {
            d.last_acquire_started_at = Some(rfc3339(SystemTime::now()));
        });
        // The per-task span tags every event emitted while the task runs with its
        // identity, so structured logs (and the panic record below) carry the
        // task_id/provider without threading them through every call site.
        let span = info_span!(
            "task",
            task_id = %session.id,
            provider = %session.provider,
        );
        // Keep a copy of the identity for the panic-observability path: the body
        // future MOVES `session`, so we can't read it back after a panic.
        let task_id = session.id.clone();
        // PANIC FIX: the body's entire lifecycle (including `permit` acquisition
        // and RAII drop) lives inside this INNER task. We retain its JoinHandle
        // instead of dropping it, so a panic surfaces as `Err(JoinError)` we can
        // observe — rather than being silently swallowed while the DB still shows
        // the task "running".
        //
        // PERMIT-RAII INVARIANT: the `OwnedSemaphorePermit` is acquired, held, and
        // dropped entirely within `body` below. It is NEVER moved out of the body
        // or into this observer. When `body` panics, unwinding runs the permit's
        // Drop where it sits on the stack, releasing the lane normally BEFORE the
        // JoinError is ever returned here. The observer therefore never holds,
        // moves, or leaks the permit.
        let body = Self::run_session_body(state.clone(), session, intent, cancellation)
            .instrument(span.clone());
        let inner = tokio::spawn(body);
        tokio::spawn(
            async move {
                if let Err(join_err) = inner.await {
                    if join_err.is_panic() {
                        // The permit is already released by unwind. Keep this observer alive until
                        // the panic terminal write commits or a competing cancellation wins.
                        error!(
                            task_id = %task_id,
                            error_kind = "panic",
                            "task panicked; persisting terminal error (permit already released)"
                        );
                        let current = state.registry.get(&task_id).ok();
                        if let Some(record) = current.as_ref().filter(|record| {
                            record.provider.is_web()
                                && matches!(
                                    record.state,
                                    SessionState::Running | SessionState::Cancelling
                                )
                        }) {
                            state.stop_provider_for_cancel(record).await;
                        }
                        if state
                            .registry
                            .get(&task_id)
                            .is_ok_and(|record| record.state == SessionState::Cancelling)
                        {
                            state.finalize_cancellation(&task_id).await;
                            return;
                        }
                        let cancellation = state.cancellations.token_for(&task_id);
                        if let Some(outcome) = state
                            .persist_error_terminal(
                                &task_id,
                                "panic",
                                "task panicked".to_string(),
                                Some(&cancellation),
                            )
                            .await
                        {
                            if outcome.transitioned {
                                state.metrics.with(|| {
                                    counter!(METRIC_TERMINAL_ERRORS_TOTAL, "kind" => "panic")
                                        .increment(1)
                                });
                            }
                        }
                    }
                    // A cancelled inner task (e.g. runtime shutdown) needs no
                    // terminal marking here; recovery handles restart-time state.
                }
                state.cancellations.remove(&task_id);
            }
            .instrument(span),
        );
    }

    fn cancellation_requested(&self, task_id: &str, token: &TaskCancellation) -> bool {
        token.is_cancelled()
            || self.registry.get(task_id).is_ok_and(|record| {
                matches!(
                    record.state,
                    SessionState::Cancelling | SessionState::Cancelled
                )
            })
    }

    async fn stop_provider_for_cancel(&self, session: &SessionRecord) {
        while !self.providers.cancel_running(session).await {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    async fn finalize_cancellation(&self, task_id: &str) {
        loop {
            match self.reaper.close_for_cancellation(task_id).await {
                Ok(true) => break,
                Ok(false) => {}
                Err(err) => {
                    warn!(task_id = %task_id, error = %err, "cancelled tab close not yet verified");
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        let intent = TerminalIntent::cancelled(task_id);
        match persist_terminal_until_settled(&self.registry, &intent, None).await {
            TerminalPersistence::Committed(_) => finish_auto_workflow(self, task_id, false),
            TerminalPersistence::Superseded(record) => {
                warn!(
                    task_id,
                    state = %record.state,
                    "cancellation finalization lost a valid competing terminal transition"
                );
            }
            TerminalPersistence::Missing => {
                error!(
                    task_id,
                    "cancelled task disappeared before terminal persistence"
                );
            }
            TerminalPersistence::CancellationRequested => unreachable!(
                "cancel terminal persistence does not observe its already-fired cancellation token"
            ),
        }
        self.cancellations.remove(task_id);
    }

    async fn persist_error_terminal(
        &self,
        task_id: &str,
        error_kind: &str,
        error_message: String,
        cancellation: Option<&TaskCancellation>,
    ) -> Option<crate::registry::TransitionOutcome> {
        let intent = TerminalIntent::error(task_id, error_kind, error_message);
        match persist_terminal_until_settled(&self.registry, &intent, cancellation).await {
            TerminalPersistence::Committed(outcome) => {
                finish_auto_workflow(self, task_id, false);
                Some(outcome)
            }
            TerminalPersistence::Superseded(record) if record.state == SessionState::Cancelling => {
                self.finalize_cancellation(task_id).await;
                None
            }
            TerminalPersistence::CancellationRequested => {
                self.finalize_cancellation(task_id).await;
                None
            }
            TerminalPersistence::Superseded(record) => {
                warn!(
                    task_id,
                    state = %record.state,
                    "error terminalization lost a valid competing transition"
                );
                None
            }
            TerminalPersistence::Missing => {
                error!(task_id, "error terminalization could not find its task");
                None
            }
        }
    }

    fn resume_cancellation(&self, session: SessionRecord) {
        let state = self.clone();
        state.cancellations.token_for(&session.id).cancel();
        tokio::spawn(async move {
            state.stop_provider_for_cancel(&session).await;
            state.finalize_cancellation(&session.id).await;
        });
    }

    fn schedule_deferred(&self, session: SessionRecord) {
        let state = self.clone();
        let cancellation = state.cancellations.token_for(&session.id);
        tokio::spawn(async move {
            let Some(not_before) = session.not_before.as_deref() else {
                state
                    .persist_error_terminal(
                        &session.id,
                        "invalid_deferred_deadline",
                        "deferred task has no not_before timestamp".to_string(),
                        Some(&cancellation),
                    )
                    .await;
                state.cancellations.remove(&session.id);
                return;
            };
            let due = match DateTime::parse_from_rfc3339(not_before) {
                Ok(value) => value.with_timezone(&Utc),
                Err(_) => {
                    state
                        .persist_error_terminal(
                            &session.id,
                            "invalid_deferred_deadline",
                            format!("invalid deferred not_before timestamp: {not_before}"),
                            Some(&cancellation),
                        )
                        .await;
                    state.cancellations.remove(&session.id);
                    return;
                }
            };
            let delay = due
                .signed_duration_since(Utc::now())
                .to_std()
                .unwrap_or(Duration::ZERO);
            tokio::select! {
                _ = cancellation.cancelled() => {
                    state.finalize_cancellation(&session.id).await;
                    return;
                }
                _ = tokio::time::sleep(delay) => {}
            }
            let current = match state.registry.get(&session.id) {
                Ok(record) if record.state == SessionState::Deferred => record,
                _ => {
                    state.cancellations.remove(&session.id);
                    return;
                }
            };
            // A later deferral may have replaced this timer. Re-check the exact persisted deadline
            // before changing state so stale timers are harmless.
            if current.not_before != session.not_before {
                state.schedule_deferred(current);
                return;
            }
            match state.registry.requeue_deferred(&session.id) {
                Ok(queued) => state.spawn_session(queued, None),
                Err(err) => {
                    if cancellation.is_cancelled() {
                        state.finalize_cancellation(&session.id).await;
                        return;
                    }
                    error!(task_id = %session.id, error = %err, "failed to requeue deferred task");
                    state
                        .persist_error_terminal(
                            &session.id,
                            "deferred_requeue",
                            format!("failed to requeue deferred task: {err}"),
                            Some(&cancellation),
                        )
                        .await;
                    state.cancellations.remove(&session.id);
                }
            }
        });
    }

    /// The per-task work body, factored out of `spawn_session` so its JoinHandle
    /// can be observed for panics. It owns the queue permit through provider execution, then
    /// releases capacity before any terminal-write retry while this same future retains task
    /// ownership and payload. The permit never escapes this future.
    async fn run_session_body(
        state: AppState,
        session: SessionRecord,
        intent: Option<String>,
        cancellation: TaskCancellation,
    ) {
        {
            let queue_group_id = session
                .queue_group_id
                .as_deref()
                .or(session.parent_task_id.as_deref())
                .unwrap_or(&session.id);
            let acquire = state
                .scheduler
                .acquire_for_provider_group(session.provider, queue_group_id);
            let permit = match tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    state.finalize_cancellation(&session.id).await;
                    return;
                }
                acquired = acquire => acquired
            } {
                Ok(permit) => permit,
                Err(err) => {
                    if state.cancellation_requested(&session.id, &cancellation) {
                        state.finalize_cancellation(&session.id).await;
                        return;
                    }
                    state
                        .persist_error_terminal(
                            &session.id,
                            "queue_acquire",
                            format!("failed to acquire queue permit: {err}"),
                            Some(&cancellation),
                        )
                        .await;
                    state.cancellations.remove(&session.id);
                    return;
                }
            };
            update_dispatch_snapshot(&state.dispatch, |d| {
                d.last_permit_acquired_at = Some(rfc3339(SystemTime::now()));
            });

            let mut mark_running_attempt = 0_usize;
            let mut running = loop {
                mark_running_attempt += 1;
                match state.registry.mark_running(&session.id) {
                    Ok(record) => break record,
                    Err(err)
                        if err.is_sqlite_busy()
                            && mark_running_attempt < MARK_RUNNING_MAX_ATTEMPTS =>
                    {
                        warn!(
                            task_id = %session.id,
                            attempt = mark_running_attempt,
                            max_attempts = MARK_RUNNING_MAX_ATTEMPTS,
                            "SQLite busy while marking task running; retrying"
                        );
                        tokio::select! {
                            biased;
                            _ = cancellation.cancelled() => {
                                drop(permit);
                                state.finalize_cancellation(&session.id).await;
                                return;
                            }
                            _ = tokio::time::sleep(MARK_RUNNING_RETRY_DELAY) => {}
                        }
                    }
                    Err(err) => {
                        drop(permit);
                        if state.cancellation_requested(&session.id, &cancellation) {
                            state.finalize_cancellation(&session.id).await;
                            return;
                        }
                        error!(
                            task_id = %session.id,
                            attempts = mark_running_attempt,
                            error = %err,
                            "failed to mark task running; terminalizing queued task"
                        );
                        state
                            .persist_error_terminal(
                                &session.id,
                                "mark_running",
                                format!(
                                    "failed to mark task running after {mark_running_attempt} attempt(s): {err}"
                                ),
                                Some(&cancellation),
                            )
                            .await;
                        state.cancellations.remove(&session.id);
                        return;
                    }
                }
            };
            update_dispatch_snapshot(&state.dispatch, |d| {
                d.last_mark_running_at = Some(rfc3339(SystemTime::now()));
            });

            if state.cancellation_requested(&running.id, &cancellation) {
                state.stop_provider_for_cancel(&running).await;
                drop(permit);
                state.finalize_cancellation(&running.id).await;
                return;
            }

            if running.provider.is_web() {
                let out_dir = state.config.storage.runtime_dir.join(&running.id);
                running = match state
                    .registry
                    .set_out_dir(&running.id, out_dir.to_string_lossy().to_string())
                {
                    Ok(record) => record,
                    Err(err) => {
                        drop(permit);
                        state
                            .persist_error_terminal(
                                &running.id,
                                "set_out_dir",
                                format!("failed to persist runner out_dir: {err}"),
                                Some(&cancellation),
                            )
                            .await;
                        state.cancellations.remove(&running.id);
                        return;
                    }
                };
                // Tab OWNERSHIP is root-only (review round-3 fix): a follow-up child reuses the ROOT's
                // tab, so it must NEVER take an owning tab lifecycle state (Open/deadline). Marking a
                // child Open would let the reaper later select/close that child row and, via the child's
                // `opened-tab.json` (which records the ROOT's nonce), close the root's physical tab —
                // even while a sibling follow-up is active. The root owns the tab + the deadline (the
                // deadline is extended by `accept_followup`); the child just drives it for its turn.
                if running.parent_task_id.is_none() {
                    let deadline = tab_deadline_from_now(&state.config, &running);
                    running = match state.registry.mark_tab_open(&running.id, Some(deadline)) {
                        Ok(record) => record,
                        Err(err) => {
                            drop(permit);
                            state
                                .persist_error_terminal(
                                    &running.id,
                                    "set_tab_open",
                                    format!("failed to persist tab lifecycle metadata: {err}"),
                                    Some(&cancellation),
                                )
                                .await;
                            state.cancellations.remove(&running.id);
                            return;
                        }
                    };
                }
            }

            if state.cancellation_requested(&running.id, &cancellation) {
                state.stop_provider_for_cancel(&running).await;
                drop(permit);
                state.finalize_cancellation(&running.id).await;
                return;
            }

            let expected_result = match state.registry.expected_result_contract(&running.id) {
                Ok(contract) => contract,
                Err(err) => {
                    drop(permit);
                    state
                        .persist_error_terminal(
                            &running.id,
                            "result_contract",
                            format!("failed to load persisted result contract: {err}"),
                            Some(&cancellation),
                        )
                        .await;
                    state.cancellations.remove(&running.id);
                    return;
                }
            };
            let chatgpt_project = match state.registry.chatgpt_project(&running.id) {
                Ok(project) => project,
                Err(err) => {
                    drop(permit);
                    state
                        .persist_error_terminal(
                            &running.id,
                            "project_metadata",
                            format!("failed to load persisted ChatGPT project selector: {err}"),
                            Some(&cancellation),
                        )
                        .await;
                    state.cancellations.remove(&running.id);
                    return;
                }
            };
            let required_app = match state.registry.required_app(&running.id) {
                Ok(app) => app,
                Err(err) => {
                    drop(permit);
                    state
                        .persist_error_terminal(
                            &running.id,
                            "app_metadata",
                            format!("failed to load persisted ChatGPT App selector: {err}"),
                            Some(&cancellation),
                        )
                        .await;
                    state.cancellations.remove(&running.id);
                    return;
                }
            };
            let request = ProviderRunRequest {
                prompt: running.prompt.clone(),
                model: running.model_alias.clone(),
                attachments: running.attachments.clone(),
                intent: intent.or_else(|| running.intent.clone()),
                chatgpt_project,
                required_app,
                expected_result,
                temporary: running.one_shot && !running.expects_followup,
            };
            #[cfg(test)]
            state
                .provider_run_attempts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // Test-only fault injection: panic WHILE the permit is still held, so
            // the test proves (a) the panic surfaces and drives a terminal error
            // and (b) the permit is released by RAII during unwind. No-op (and
            // absent) in production builds.
            #[cfg(test)]
            if state.panic_in_run.load(std::sync::atomic::Ordering::SeqCst) {
                panic!("injected provider panic for test");
            }
            enum ProviderExecution {
                Finished(Result<ProviderRunResult, ProviderError>),
                Cancelled,
            }
            let execution = tokio::select! {
                biased;
                _ = cancellation.cancelled() => ProviderExecution::Cancelled,
                result = state.providers.run(&running, request) => ProviderExecution::Finished(result),
            };
            let result = match execution {
                ProviderExecution::Finished(result)
                    if !state.cancellation_requested(&running.id, &cancellation) =>
                {
                    result
                }
                ProviderExecution::Finished(_) | ProviderExecution::Cancelled => {
                    state.stop_provider_for_cancel(&running).await;
                    drop(permit);
                    state.finalize_cancellation(&running.id).await;
                    return;
                }
            };

            let (terminal_intent, succeeded, error_metrics, timed_out) = match result {
                Ok(ProviderRunResult {
                    model_id,
                    text,
                    out_dir,
                }) => (
                    TerminalIntent::done(&running.id, model_id, text, out_dir),
                    true,
                    None,
                    false,
                ),
                Err(ProviderError::Deferred {
                    not_before,
                    retry_mode,
                    next_model_attempt,
                    reason,
                }) => {
                    let deferred = crate::retry::validate_deferred(
                        &not_before,
                        &retry_mode,
                        next_model_attempt,
                        running.model_attempt,
                        state
                            .config
                            .providers
                            .chatgpt_runner_max_model_retries
                            .max(1),
                        running.mini_retry_reconstructable,
                        Utc::now(),
                        Duration::from_secs(
                            state.config.providers.chatgpt_retry_min_seconds.max(600),
                        ),
                    );
                    let terminal_message = match deferred {
                        Ok(validated) => match state.registry.mark_deferred(
                            &running.id,
                            &validated.not_before,
                            &validated.retry_mode,
                            validated.next_model_attempt,
                        ) {
                            Ok(deferred) => {
                                update_dispatch_snapshot(&state.dispatch, |d| {
                                    d.last_terminal_at = Some(rfc3339(SystemTime::now()));
                                });
                                drop(permit);
                                state.schedule_deferred(deferred);
                                return;
                            }
                            Err(mark_err) => {
                                error!(task_id = %running.id, error = %mark_err, "failed to persist deferred retry");
                                format!("failed to persist validated deferred retry: {mark_err}")
                            }
                        },
                        Err(message) => message,
                    };
                    let message = if terminal_message.is_empty() {
                        reason
                    } else {
                        terminal_message
                    };
                    (
                        TerminalIntent::error(&running.id, "pro_downgrade_retry_rejected", message),
                        false,
                        Some(("pro_downgrade_retry_rejected".to_string(), false)),
                        false,
                    )
                }
                Err(err) => {
                    let kind = provider_error_kind(&err);
                    let pro_activity_reject = is_pro_activity_reject(&err);
                    let timed_out = matches!(err, ProviderError::RunnerTimeout { .. });
                    (
                        TerminalIntent::error(&running.id, kind, err.to_string()),
                        false,
                        Some((kind.to_string(), pro_activity_reject)),
                        timed_out,
                    )
                }
            };

            // Provider capacity and terminal-write ownership are separate. Release the lane as soon
            // as the provider is finished, but keep this worker and its cancellation token alive
            // until the consumed result is committed or a competing cancellation/terminal wins.
            drop(permit);
            let persisted = persist_terminal_until_settled(
                &state.registry,
                &terminal_intent,
                Some(&cancellation),
            )
            .await;
            let terminal = match persisted {
                TerminalPersistence::Committed(outcome) => outcome,
                TerminalPersistence::Superseded(record)
                    if record.state == SessionState::Cancelling =>
                {
                    state.stop_provider_for_cancel(&running).await;
                    state.finalize_cancellation(&running.id).await;
                    return;
                }
                TerminalPersistence::CancellationRequested => {
                    state.stop_provider_for_cancel(&running).await;
                    state.finalize_cancellation(&running.id).await;
                    return;
                }
                TerminalPersistence::Superseded(record) => {
                    warn!(
                        task_id = %running.id,
                        state = %record.state,
                        "terminal result lost a valid competing transition"
                    );
                    state.cancellations.remove(&running.id);
                    return;
                }
                TerminalPersistence::Missing => {
                    error!(task_id = %running.id, "terminal result could not be persisted because the task disappeared");
                    state.cancellations.remove(&running.id);
                    return;
                }
            };

            finish_auto_workflow(&state, &running.id, succeeded);
            if terminal.transitioned {
                if let Some((kind, pro_activity_reject)) = error_metrics.as_ref() {
                    state.metrics.with(|| {
                        counter!(METRIC_TERMINAL_ERRORS_TOTAL, "kind" => kind.clone()).increment(1);
                        if *pro_activity_reject {
                            counter!(METRIC_PRO_ACTIVITY_REJECTS_TOTAL).increment(1);
                        }
                    });
                }
            }

            let mut post_cleanup_task_id = None;
            let record = terminal.record;
            if record.provider.is_web() && record.parent_task_id.is_none() {
                let deadline = tab_deadline_from_now(&state.config, &record);
                if let Err(mark_err) = state
                    .registry
                    .refresh_terminal_tab_deadline_if_open(&record.id, deadline)
                {
                    warn!(
                        task_id = %record.id,
                        error = %mark_err,
                        "failed to persist terminal tab deadline; relying on inline or maintenance cleanup"
                    );
                }
                if timed_out {
                    post_cleanup_task_id = Some(record.id.clone());
                }
            }

            update_dispatch_snapshot(&state.dispatch, |d| {
                d.last_terminal_at = Some(rfc3339(SystemTime::now()));
            });

            // Best-effort post-timeout tab close, now OFF the critical path and time-budgeted.
            // If it fails or overruns the budget, the tab is already marked open with a
            // deadline, so the retention/tab sweep reclaims it later — no permit is at stake
            // either way (the budget bounds cooperative awaits, not synchronous archive work).
            if let Some(task_id) = post_cleanup_task_id {
                match tokio::time::timeout(
                    POST_TIMEOUT_CLEANUP_BUDGET,
                    state.reaper.confirm_done(&task_id),
                )
                .await
                {
                    Ok(Ok(report)) => {
                        if !report.closed_owned_tab {
                            warn!(
                                task_id = %task_id,
                                note = %report.note,
                                "post-timeout tab close: nothing closed"
                            );
                        }
                    }
                    Ok(Err(reap_err)) => {
                        warn!(
                            task_id = %task_id,
                            error = %reap_err,
                            "post-timeout tab cleanup failed; retention sweep will retry"
                        );
                    }
                    Err(_) => {
                        warn!(
                            task_id = %task_id,
                            budget = ?POST_TIMEOUT_CLEANUP_BUDGET,
                            "post-timeout tab cleanup exceeded budget; retention sweep will retry"
                        );
                    }
                }
            }
            state.cancellations.remove(&running.id);
            // `permit` drops HERE at the end of this block (or earlier on an
            // explicit `drop(permit)`/early `return`), releasing the lane via
            // RAII. On a panic anywhere above, the same Drop runs during unwind.
        }
    }
}

// ---- Prometheus metrics (daemon-only `/metrics`) -----------------------------------------
//
// HARD cardinality rule (mirrored in tests): NO metric may ever be labelled by `task_id` or
// any other unbounded value. Only fixed-cardinality labels are permitted — `state` (the 9
// SessionStates), `provider` (the 3 ProviderKinds), and `kind` (the fixed `provider_error_kind`
// variants). Everything else is an unlabelled gauge/counter.

const METRIC_WEB_PERMITS: &str = "webai_web_permits_available";
const METRIC_NVIDIA_PERMITS: &str = "webai_nvidia_permits_available";
const METRIC_OLDEST_QUEUED_AGE: &str = "webai_oldest_queued_age_seconds";
const METRIC_OLDEST_RUNNING_WEB_AGE: &str = "webai_oldest_running_web_age_seconds";
const METRIC_DISPATCH_DEGRADED: &str = "webai_dispatch_degraded";
const METRIC_TASKS_BY_STATE: &str = "webai_tasks_by_state";
const METRIC_MAINT_LAST_DURATION_MS: &str = "webai_maintenance_last_duration_ms";
const METRIC_MAINT_TAB_RECLAIM_CLOSED: &str = "webai_maintenance_tab_reclaim_closed";
const METRIC_MAINT_ORPHAN_TABS_CLOSED: &str = "webai_maintenance_orphan_tabs_closed";
const METRIC_MAINT_RETENTION_REAPED: &str = "webai_maintenance_retention_reaped";

const METRIC_SUBMISSIONS_TOTAL: &str = "webai_submissions_total";
const METRIC_TERMINAL_ERRORS_TOTAL: &str = "webai_terminal_errors_total";
const METRIC_PRO_ACTIVITY_REJECTS_TOTAL: &str = "webai_pro_activity_rejects_total";
const METRIC_WEB_RETRIES_TOTAL: &str = "webai_web_retries_total";

/// The `SessionState` wire labels, so `webai_tasks_by_state{state="..."}` always reports a
/// fixed set of series (including zeros) rather than appearing/disappearing with the DB.
const ALL_STATE_LABELS: [&str; 9] = [
    "queued",
    "running",
    "deferred",
    "cancelling",
    "cancelled",
    "done",
    "error",
    "confirmed",
    "reaped",
];

/// Owns a per-`AppState` Prometheus recorder and its render handle. The recorder is local
/// (never installed globally, no HTTP listener); emits and renders are scoped via
/// `metrics::with_local_recorder` over synchronous closures.
struct MetricsState {
    recorder: PrometheusRecorder,
    handle: PrometheusHandle,
}

impl MetricsState {
    fn new() -> Self {
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let state = Self { recorder, handle };
        state.describe_and_seed();
        state
    }

    /// Run a synchronous closure with this recorder active as the thread-local recorder.
    /// The closure MUST NOT `.await`: the local-recorder guard is thread-local and would not
    /// follow the task across an await/thread hop.
    fn with<T>(&self, f: impl FnOnce() -> T) -> T {
        metrics::with_local_recorder(&self.recorder, f)
    }

    /// Register descriptions and seed the zero-valued series so a freshly started daemon
    /// already exposes every metric (counters at 0, the full `state` label set at 0) instead
    /// of metrics popping into existence only after the first event.
    fn describe_and_seed(&self) {
        self.with(|| {
            describe_gauge!(METRIC_WEB_PERMITS, "Free web-lane queue permits.");
            describe_gauge!(METRIC_NVIDIA_PERMITS, "Free nvidia-lane queue permits.");
            describe_gauge!(
                METRIC_OLDEST_QUEUED_AGE,
                "Age in seconds of the oldest still-queued web-lane task (0 if none)."
            );
            describe_gauge!(
                METRIC_OLDEST_RUNNING_WEB_AGE,
                "Age in seconds of the oldest running web-lane task (0 if none)."
            );
            describe_gauge!(
                METRIC_DISPATCH_DEGRADED,
                "1 when dispatch health is degraded (same signal as /healthz 503), else 0."
            );
            describe_gauge!(
                METRIC_TASKS_BY_STATE,
                "Count of tasks in each session state."
            );
            describe_gauge!(
                METRIC_MAINT_LAST_DURATION_MS,
                "Duration in ms of the last maintenance sweep."
            );
            describe_gauge!(
                METRIC_MAINT_TAB_RECLAIM_CLOSED,
                "Tabs closed by the last tab-reclaim sweep."
            );
            describe_gauge!(
                METRIC_MAINT_ORPHAN_TABS_CLOSED,
                "Orphan tabs closed by the last orphan-tab sweep."
            );
            describe_gauge!(
                METRIC_MAINT_RETENTION_REAPED,
                "Sessions reaped by the last retention sweep."
            );

            describe_counter!(METRIC_SUBMISSIONS_TOTAL, "Tasks accepted at /v1/tasks.");
            describe_counter!(
                METRIC_TERMINAL_ERRORS_TOTAL,
                "Tasks that reached a terminal error, by provider_error_kind."
            );
            describe_counter!(
                METRIC_PRO_ACTIVITY_REJECTS_TOTAL,
                "Runs rejected because Activity did not report exact Pro thinking provenance."
            );
            describe_counter!(
                METRIC_WEB_RETRIES_TOTAL,
                "Web-lane retries (reserved for Stage L; 0 until wired)."
            );

            // Seed the UNLABELLED counters at 0 so they are always present from boot. The labelled
            // terminal-error series (webai_terminal_errors_total{kind=...}) is intentionally NOT
            // pre-seeded per kind: that would need a canonical list of provider_error_kind values
            // which could silently drift from provider_error_kind(); those series appear on first
            // occurrence (handle the absent-series gap in queries with `or vector(0)`).
            counter!(METRIC_SUBMISSIONS_TOTAL).increment(0);
            counter!(METRIC_PRO_ACTIVITY_REJECTS_TOTAL).increment(0);
            counter!(METRIC_WEB_RETRIES_TOTAL).increment(0);
        });
    }

    fn render(&self) -> String {
        self.handle.render()
    }
}

#[derive(Clone)]
pub struct ProviderSet {
    chatgpt: ChatGptProvider,
    gemini: GeminiProvider,
    nvidia: NvidiaProvider,
}

impl ProviderSet {
    pub fn new(config: &AppConfig) -> Self {
        let mut providers = config.providers.clone();
        // Do not rely on callers having reached AppConfig::normalize_paths(), which is
        // where the deserialized top-level [runner] table is copied into
        // ProvidersConfig. Production loads go through normalize_paths(), but direct
        // bootstrap/test construction can otherwise regress to ProvidersConfig's stale
        // RunnerConfig::default(). ProviderSet has the full AppConfig, so make the copy
        // explicit here before using the provider constructors.
        providers.runner = config.runner.clone();

        Self {
            // from_provider_config applies the [runner] table (engine, node_path,
            // ts_runner_script, gate_bin) via with_runner_config. The bare ::new
            // constructors silently use RunnerConfig::default() — which dropped the
            // configured gate_bin (→ webai-gate ENOENT) and ts_runner_script (→ the
            // non-existent staged default), so every daemon-driven rust_ts run failed
            // to launch. Always construct from the loaded provider config.
            chatgpt: ChatGptProvider::from_provider_config(
                config.storage.runtime_dir.clone(),
                &providers,
            ),
            gemini: GeminiProvider::from_provider_config(
                config.storage.runtime_dir.clone(),
                &providers,
            ),
            nvidia: NvidiaProvider::new(
                NvidiaModelStore::new(providers.nvidia_models_path.clone()),
                NvidiaProviderOptions {
                    nvidia_key_file: providers.nvidia_key_file.clone(),
                    nvidia_env_path: providers.nvidia_env_path.clone(),
                    per_key_rpm: providers.nvidia_per_key_rpm,
                    max_concurrency: providers.nvidia_max_concurrency,
                    retry_max_seconds: providers.nvidia_retry_max_seconds,
                    request_timeout_seconds: providers.nvidia_request_timeout_seconds,
                    agent_roots: providers.agent_roots.clone(),
                    agent_max_tool_iterations: providers.agent_max_tool_iterations,
                },
            ),
        }
    }

    pub fn with_registry(mut self, registry: Arc<Registry>) -> Self {
        self.chatgpt.set_registry(registry);
        self
    }

    pub async fn run(
        &self,
        session: &SessionRecord,
        request: ProviderRunRequest,
    ) -> Result<ProviderRunResult, ProviderError> {
        match session.provider {
            ProviderKind::Chatgpt => self.chatgpt.run(session, request).await,
            ProviderKind::Gemini => self.gemini.run(session, request).await,
            ProviderKind::Nvidia => self.nvidia.run(session, request).await,
        }
    }

    pub async fn cancel_running(&self, session: &SessionRecord) -> bool {
        if !session.provider.is_web() {
            return true;
        }
        let Some(out_dir) = session.out_dir.as_deref() else {
            return true;
        };
        crate::provider::chatgpt::terminate_runner_for_out_dir(std::path::Path::new(out_dir)).await
    }

    pub fn reload_nvidia_models(&self) -> Result<(), ProviderError> {
        self.nvidia.model_store().reload()
    }
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .merge(readiness_routes())
        .merge(task_client_routes(&state))
        .merge(operator_routes(&state))
        .with_state(state)
}

/// (a) PUBLIC, content-free. No auth layer (loopback bind is the only listener).
fn readiness_routes() -> Router<AppState> {
    Router::new()
        .route("/readyz", get(readyz))
        .route("/healthz", get(healthz))
}

/// (b) task-client. Two layers => two merged sub-routers (route_layer is per sub-router;
/// the GET /v1/tasks operator method and the POST /v1/tasks service method merge cleanly
/// because they differ by method).
fn task_client_routes(state: &AppState) -> Router<AppState> {
    let submit = Router::new()
        .route("/v1/tasks", post(submit_task))
        .route("/v1/submissions/recover", post(recover_submission))
        .route("/v1/dispatch/status", get(get_status))
        .route_layer(from_fn_with_state(state.clone(), service_auth_middleware));
    let per_task = Router::new()
        .route("/v1/tasks/{id}/status", get(task_status))
        .route("/v1/tasks/{id}/result", get(get_result))
        .route(
            "/v1/tasks/{id}/objects/{filename}",
            get(download_result_object),
        )
        .route("/v1/tasks/{id}/cancel", post(cancel_task))
        .route("/v1/tasks/{id}/confirm-done", post(confirm_done))
        .route("/v1/tasks/{id}/keep-open", post(keep_open))
        .route_layer(from_fn_with_state(
            state.clone(),
            task_capability_middleware,
        ));
    submit.merge(per_task)
}

/// (c) operator, fail-closed.
fn operator_routes(state: &AppState) -> Router<AppState> {
    Router::new()
        .route("/v1/tasks", get(list_tasks))
        .route("/v1/tasks/{id}", get(get_task))
        .route("/v1/status", get(get_status))
        .route("/metrics", get(metrics))
        .route("/v1/reap-sweep", post(reap_sweep))
        .route("/v1/tab-sweep", post(tab_sweep))
        .route("/v1/orphan-tab-sweep", post(orphan_tab_sweep))
        .route("/v1/reload", post(reload_config))
        .route("/v1/workflow/status", get(workflow_status))
        .route("/v1/workflow/list", get(workflow_list))
        .route("/v1/workflow/advance", post(advance_workflow))
        .route_layer(from_fn_with_state(state.clone(), operator_auth_middleware))
}

/// (b) entry gate for POST /v1/tasks: a service bearer OR the operator bearer.
async fn service_auth_middleware(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let authorization = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let service = ServiceCredential::new(Some(state.service_token.clone()));
    let operator = OperatorCredential::new(state.operator_token.clone());
    if service.matches_bearer(authorization) || operator.matches_bearer(authorization) {
        next.run(request).await
    } else {
        ApiError::unauthorized("missing or invalid bearer token").into_response()
    }
}

/// (c) operator surface: FAIL CLOSED when no operator credential is configured.
async fn operator_auth_middleware(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let operator = OperatorCredential::new(state.operator_token.clone());
    if !operator.is_configured() {
        return ApiError::service_unavailable("operator API is disabled").into_response();
    }
    let authorization = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    if operator.matches_bearer(authorization) {
        next.run(request).await
    } else {
        ApiError::unauthorized("missing or invalid bearer token").into_response()
    }
}

/// (b) per-task gate: a TaskCapability whose audience == {id}.
async fn task_capability_middleware(
    State(state): State<AppState>,
    Path(parameters): Path<HashMap<String, String>>,
    request: Request,
    next: Next,
) -> Response {
    let Some(id) = parameters.get("id") else {
        return ApiError::bad_request("task route omitted its task id").into_response();
    };
    let token = request
        .headers()
        .get(wire::HEADER_TASK_CAPABILITY)
        .and_then(|v| v.to_str().ok());
    let Some(token) = token else {
        return ApiError::unauthorized("missing task capability").into_response();
    };
    if task_capability_authorizes(&state, token, id, unix_now()) {
        next.run(request).await
    } else {
        ApiError::unauthorized("invalid task capability").into_response()
    }
}

fn task_capability_authorizes(state: &AppState, token: &str, task_id: &str, now: u64) -> bool {
    match TaskCapability::verify(&state.signing_key, token, task_id, now) {
        Ok(()) => true,
        Err(CapabilityError::Expired) => state.registry.get(task_id).is_ok_and(|record| {
            task_lifecycle_authorizes_expired_capability(&state.config, &record, now)
        }),
        Err(_) => false,
    }
}

fn task_lifecycle_authorizes_expired_capability(
    config: &AppConfig,
    record: &SessionRecord,
    now: u64,
) -> bool {
    if !record.state.is_terminal() {
        return true;
    }
    if record.state == SessionState::Reaped {
        return false;
    }
    let Some(completed_at) = record
        .completed_at
        .as_deref()
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .and_then(|value| u64::try_from(value.timestamp()).ok())
    else {
        return false;
    };
    let retention = if record.state == SessionState::Error
        || record.state == SessionState::Cancelled
        || record.error_kind.is_some()
    {
        config.retention.error_ttl_hours.saturating_mul(3600)
    } else {
        config.retention.finished_ttl_hours.saturating_mul(3600)
    };
    now.saturating_sub(completed_at) <= retention
}

#[derive(Debug, Serialize)]
struct HealthResponse<'a> {
    ok: bool,
    status: &'a str,
    service: &'a str,
}

/// `/readyz` is the PUBLIC, content-free readiness probe. Body is `{"ready":bool}` only —
/// no `reason`/queue/permit details are exposed on the public surface.
#[derive(Serialize)]
struct ReadyResponse {
    ready: bool,
}

async fn readyz(State(state): State<AppState>) -> Response {
    let health = compute_dispatch_health(&state);
    let code = if health.ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (code, Json(ReadyResponse { ready: health.ok })).into_response()
}

/// `/healthz` now reflects DISPATCH liveness, not just process liveness. The daemon-stuck
/// incident showed a hardcoded `{ok:true}` masking a wedged queue. We classify health from
/// the same signal `/v1/status` exposes and return HTTP 503 on `degraded`, so a gateway or
/// monitoring probe naturally fails CLOSED instead of piling work onto a dead worker.
/// The public body is sanitized (no `reason`); `compute_dispatch_health` still computes
/// `reason` for the operator `/v1/status` + `/metrics` surfaces.
async fn healthz(State(state): State<AppState>) -> Response {
    let health = compute_dispatch_health(&state);
    let body = Json(HealthResponse {
        ok: health.ok,
        status: health.status,
        service: "webai-dispatch",
    });
    let code = if health.ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (code, body).into_response()
}

/// Prometheus exposition content type (text format version 0.0.4).
const PROMETHEUS_CONTENT_TYPE: &str = "text/plain; version=0.0.4";

/// Daemon-only `/metrics`. Projects the daemon's ALREADY-COMPUTED health/dispatch/registry
/// state into gauges, then renders the accumulated counters + these gauges in the Prometheus
/// exposition format. No new listener/port: this runs on the existing loopback router, and the
/// recorder is the per-`AppState` local recorder (never global, no HTTP listener of its own).
///
/// All gauge writes and the render happen inside a single synchronous `metrics_state.with`
/// closure so the thread-local recorder guard never spans an `.await`. We compute the snapshots
/// (which do block on the registry) BEFORE entering that closure.
async fn metrics(State(state): State<AppState>) -> Response {
    // Reuse the exact dispatch-health computation that backs `/healthz` and `/v1/status`, so the
    // gauges can never disagree with those endpoints (single source of truth).
    let health = compute_dispatch_health(&state);
    let counts_by_state = state.registry.count_by_state().unwrap_or_default();
    let maintenance = read_maintenance_snapshot(&state.maintenance);

    let body = state.metrics.with(|| {
        gauge!(METRIC_WEB_PERMITS).set(health.info.available_web as f64);
        gauge!(METRIC_NVIDIA_PERMITS).set(health.info.available_nvidia as f64);
        gauge!(METRIC_OLDEST_QUEUED_AGE)
            .set(health.info.oldest_queued_age_seconds.unwrap_or(0) as f64);
        gauge!(METRIC_OLDEST_RUNNING_WEB_AGE)
            .set(health.info.oldest_running_web_age_seconds.unwrap_or(0) as f64);
        gauge!(METRIC_DISPATCH_DEGRADED).set(if health.ok { 0.0 } else { 1.0 });

        // Fixed 6-series gauge: emit every state (0 when absent) so the series set is stable.
        for label in ALL_STATE_LABELS {
            let value = counts_by_state.get(label).copied().unwrap_or(0);
            gauge!(METRIC_TASKS_BY_STATE, "state" => label).set(value as f64);
        }

        // Cheap maintenance-sweep gauges (readily available from the snapshot).
        gauge!(METRIC_MAINT_LAST_DURATION_MS).set(maintenance.last_duration_ms.unwrap_or(0) as f64);
        gauge!(METRIC_MAINT_TAB_RECLAIM_CLOSED).set(maintenance.tab_reclaim_closed as f64);
        gauge!(METRIC_MAINT_ORPHAN_TABS_CLOSED).set(maintenance.orphan_tabs_closed as f64);
        gauge!(METRIC_MAINT_RETENTION_REAPED).set(maintenance.retention_reaped as f64);

        state.metrics.render()
    });

    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, PROMETHEUS_CONTENT_TYPE)],
        body,
    )
        .into_response()
}

/// Per-submission dispatch milestones. A wedge anywhere in the pipeline shows up as a stale
/// timestamp: `last_acquire_started_at` advancing while `last_permit_acquired_at` /
/// `last_mark_running_at` lag means tasks are stuck before/at the semaphore (the permit-leak
/// or ps-hang signatures). Everything is best-effort metadata for honest health; it never
/// gates dispatch itself.
#[derive(Debug, Clone, Default, Serialize)]
struct DispatchSnapshot {
    last_submitted_at: Option<String>,
    last_acquire_started_at: Option<String>,
    last_permit_acquired_at: Option<String>,
    last_mark_running_at: Option<String>,
    last_terminal_at: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
struct DispatchHealthInfo {
    available_web: usize,
    available_nvidia: usize,
    oldest_queued_age_seconds: Option<u64>,
    oldest_running_web_age_seconds: Option<u64>,
    snapshot: DispatchSnapshot,
}

#[derive(Debug, Clone, Default, Serialize)]
struct MaintenanceSnapshot {
    last_started_at: Option<String>,
    last_completed_at: Option<String>,
    last_duration_ms: Option<u64>,
    last_error: Option<String>,
    downloads_ok: bool,
    tab_reclaim_selected: usize,
    tab_reclaim_closed: usize,
    orphan_tabs_ours_to_close: usize,
    orphan_tabs_unknown_reported: usize,
    orphan_tabs_closed: usize,
    retention_reap_selected: usize,
    retention_reaped: usize,
}

#[derive(Debug, Serialize)]
struct RunnerStatusInfo {
    chatgpt_engine: String,
    gemini_engine: String,
}

#[derive(Debug, Serialize)]
struct LimitStatusInfo {
    active_web: usize,
    active_nvidia: usize,
}

#[derive(Debug, Serialize)]
struct DbStatusInfo {
    ok: bool,
    counts_by_state: std::collections::BTreeMap<String, usize>,
    error: Option<String>,
}

#[derive(Debug, Serialize)]
struct DispatchStatusResponse {
    ok: bool,
    status: &'static str,
    reason: Option<String>,
    service: &'static str,
    runner: RunnerStatusInfo,
    limits: LimitStatusInfo,
    dispatch: DispatchHealthInfo,
    maintenance: MaintenanceSnapshot,
    db: DbStatusInfo,
}

async fn get_status(State(state): State<AppState>) -> Json<DispatchStatusResponse> {
    let (db_ok, counts_by_state, db_error) = match state.registry.count_by_state() {
        Ok(counts) => (true, counts, None),
        Err(err) => (
            false,
            std::collections::BTreeMap::new(),
            Some(err.to_string()),
        ),
    };
    let maintenance = read_maintenance_snapshot(&state.maintenance);
    let health = compute_dispatch_health(&state);
    Json(DispatchStatusResponse {
        // Keep the historical `ok` meaning (DB reachable + maintenance clean) AND require
        // dispatch to be healthy, so a wedged queue flips `ok` to false here too.
        ok: db_ok && maintenance.last_error.is_none() && health.ok,
        status: health.status,
        reason: health.reason,
        service: "webai-dispatch",
        runner: RunnerStatusInfo {
            chatgpt_engine: state.config.runner.chatgpt_engine.clone(),
            gemini_engine: state.config.runner.gemini_engine.clone(),
        },
        limits: LimitStatusInfo {
            active_web: state.scheduler.web_capacity(),
            active_nvidia: state.config.limits.active_nvidia,
        },
        dispatch: health.info,
        maintenance,
        db: DbStatusInfo {
            ok: db_ok,
            counts_by_state,
            error: db_error,
        },
    })
}

/// Threshold past which a still-`queued` web task is treated as evidence the dispatcher is
/// wedged (not just "Pro is thinking" — a thinking task is already `running`). Generous
/// enough to never false-positive on a brief acquire delay.
const QUEUE_WEDGE_THRESHOLD_SECONDS: u64 = 120;

struct DispatchHealth {
    ok: bool,
    status: &'static str,
    reason: Option<String>,
    info: DispatchHealthInfo,
}

/// Honest dispatch-liveness classification, shared by `/healthz` and `/v1/status`.
///
/// `degraded` when there is at least one web task queued longer than the threshold AND there
/// is web-lane capacity that is not being taken up — i.e. a free permit with nothing moving
/// to `running` (pre-acquire wedge: the bounded-`ps` hole, or a lost spawn) OR zero free
/// permits while the DB shows fewer `running` than the configured cap (permit leak: slots
/// held by tasks already terminal). Both are exactly the incident's signatures. A DB read
/// failure is reported as degraded with a reason rather than silently "ok".
fn compute_dispatch_health(state: &AppState) -> DispatchHealth {
    use crate::queue::QueueLane;

    let available_web = state.scheduler.available_permits(QueueLane::Web);
    let available_nvidia = state.scheduler.available_permits(QueueLane::Nvidia);
    let snapshot = read_dispatch_snapshot(&state.dispatch);

    // Scan queued + running rows for ALL web-lane providers, not just ChatGPT. The web lane
    // is shared by every `provider.is_web()` provider (chatgpt AND gemini per queue.rs
    // `lane_for`), so a Gemini task can hold a web permit and a Gemini row can be the oldest
    // starving queued task. Counting only ChatGPT would miss both. (review fix #1)
    let mut oldest_queued_age_seconds: Option<u64> = None;
    let mut oldest_running_web_age_seconds: Option<u64> = None;
    let mut running_web_count: usize = 0;
    let mut query_error: Option<String> = None;
    for provider in WEB_LANE_PROVIDERS {
        match state
            .registry
            .list(10_000, Some(provider), Some(SessionState::Queued))
        {
            Ok(rows) => {
                let oldest = rows.iter().filter_map(queued_age_seconds).max();
                oldest_queued_age_seconds = match (oldest_queued_age_seconds, oldest) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
            }
            Err(err) => query_error = Some(format!("queued-scan ({provider:?}) failed: {err}")),
        }
        match state
            .registry
            .list(10_000, Some(provider), Some(SessionState::Running))
        {
            Ok(rows) => {
                running_web_count += rows.len();
                let oldest = rows.iter().filter_map(running_age_seconds).max();
                oldest_running_web_age_seconds = match (oldest_running_web_age_seconds, oldest) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
            }
            Err(err) => query_error = Some(format!("running-scan ({provider:?}) failed: {err}")),
        }
    }

    let info = DispatchHealthInfo {
        available_web,
        available_nvidia,
        oldest_queued_age_seconds,
        oldest_running_web_age_seconds,
        snapshot,
    };

    if let Some(reason) = query_error {
        return DispatchHealth {
            ok: false,
            status: "degraded",
            reason: Some(reason),
            info,
        };
    }

    let cap_web = state.scheduler.web_capacity();
    // The budget past which a still-`Running` web task is treated as wedged-in-place rather than
    // "Pro is still thinking". `chatgpt_max_wait_minutes` is the provider's own max_wait for a web
    // run, so a task running LONGER than that (plus a grace margin to absorb poll/cleanup slack)
    // should already have been terminalized; if it is still `Running`, the worker is stuck while
    // holding the web permit — a leak the saturation branch cannot see (it counts running==cap as
    // healthy regardless of age).
    let running_budget_seconds = state
        .config
        .providers
        .chatgpt_max_wait_minutes
        .saturating_mul(60)
        .saturating_add(RUNNING_WEDGE_GRACE_SECONDS);

    // Order matters: the queue-wedge / permit-leak classifier runs first (unchanged), so the
    // Stage-0 signatures keep their exact precedence and wording. Only if that says "not wedged"
    // do we additionally check the running-age condition, which is the new, orthogonal signal.
    match classify_web_lane_wedge(
        oldest_queued_age_seconds,
        available_web,
        running_web_count,
        cap_web,
    ) {
        Some(reason) => DispatchHealth {
            ok: false,
            status: "degraded",
            reason: Some(reason),
            info,
        },
        None => match classify_running_web_wedge(
            oldest_running_web_age_seconds,
            running_web_count,
            running_budget_seconds,
        ) {
            Some(reason) => DispatchHealth {
                ok: false,
                status: "degraded",
                reason: Some(reason),
                info,
            },
            None => DispatchHealth {
                ok: true,
                status: "ok",
                reason: None,
                info,
            },
        },
    }
}

/// Pure wedge decision, isolated so the lane-accounting logic is directly testable.
///
/// Returns `Some(reason)` when the web lane looks wedged: the oldest queued web task has been
/// waiting at least `QUEUE_WEDGE_THRESHOLD_SECONDS` AND either there is a free web permit with
/// nothing dispatching (pre-acquire wedge), or zero free permits while fewer WEB-LANE tasks are
/// running than the cap (permit leak: slots held by tasks no longer running). When zero free
/// permits and web-lane running == cap, the lane is genuinely saturated → `None` (healthy).
///
/// `running_web_count` MUST be the web-lane running count, not the global running count: a
/// global count would let N running Nvidia tasks mask N leaked web permits (the exact
/// false-negative the first review caught).
fn classify_web_lane_wedge(
    oldest_queued_age_seconds: Option<u64>,
    available_web: usize,
    running_web_count: usize,
    cap_web: usize,
) -> Option<String> {
    let age = oldest_queued_age_seconds?;
    if age < QUEUE_WEDGE_THRESHOLD_SECONDS {
        return None;
    }
    if available_web > 0 {
        Some(format!(
            "oldest queued web task is {age}s old with {available_web} free web permit(s) and nothing dispatching (pre-acquire wedge)"
        ))
    } else if running_web_count < cap_web {
        Some(format!(
            "oldest queued web task is {age}s old, zero free web permits, but only {running_web_count} web-lane task(s) running (< cap {cap_web}): permits held by non-running tasks (leak)"
        ))
    } else {
        // Zero free permits and web-lane running == cap: genuinely saturated, NOT wedged.
        None
    }
}

/// Grace margin added to `chatgpt_max_wait_minutes` before a still-`Running` web task is
/// treated as wedged. Absorbs poll-interval slack and post-timeout terminalization latency so a
/// task that is about to be terminalized on schedule never trips this. Generous on purpose: a
/// false positive here flips `/healthz` to 503, so we only fire well past the point where a
/// healthy run would already have finished or errored.
const RUNNING_WEDGE_GRACE_SECONDS: u64 = 300;

/// Pure running-age wedge decision, isolated for direct testing.
///
/// Returns `Some(reason)` when the oldest `Running` web-lane task has been running longer than
/// `running_budget_seconds` (= `chatgpt_max_wait_minutes` + grace) WHILE at least one web task is
/// running — i.e. a web permit is held by a task that has blown past the budget by which it should
/// already have completed or been terminalized. That is a permit "leaked in place" by a wedged
/// worker, which the saturation branch of `classify_web_lane_wedge` cannot detect because it
/// treats running==cap as healthy regardless of how long those runners have been stuck.
///
/// Why this does NOT false-positive on normal saturation: a normally-running task (even one
/// saturating the lane) has an age far below the provider's own `chatgpt_max_wait_minutes`
/// max_wait; only a task that has exceeded that budget *plus* the grace margin — i.e. one that
/// should already be terminal — trips this. The condition keys on AGE, not on permit count or
/// running==cap, so a busy-but-young lane stays healthy and a stuck-but-old lane is flagged.
fn classify_running_web_wedge(
    oldest_running_web_age_seconds: Option<u64>,
    running_web_count: usize,
    running_budget_seconds: u64,
) -> Option<String> {
    let age = oldest_running_web_age_seconds?;
    // A web task being `Running` means it holds a web-lane permit; guard on the count too so we
    // never fire on a stale/parse-only age with nothing actually running.
    if running_web_count == 0 {
        return None;
    }
    if age <= running_budget_seconds {
        return None;
    }
    Some(format!(
        "oldest running web task has been running {age}s (> budget {running_budget_seconds}s = chatgpt_max_wait_minutes + grace) while holding a web permit: runner wedged past its budget (permit leaked in place)"
    ))
}

/// Providers that share the web (browser) lane semaphore — mirror of `provider.is_web()`
/// / `queue::Scheduler::lane_for`. Kept here so dispatch-health lane accounting can never
/// drift from the scheduler's notion of "web lane".
const WEB_LANE_PROVIDERS: [ProviderKind; 2] = [ProviderKind::Chatgpt, ProviderKind::Gemini];

/// Seconds a session has been sitting in `queued`, from its `queued_at` timestamp to now.
/// Returns None if the row is not queued or the timestamp cannot be parsed.
fn queued_age_seconds(record: &SessionRecord) -> Option<u64> {
    if record.state != SessionState::Queued {
        return None;
    }
    let queued_at = DateTime::parse_from_rfc3339(&record.queued_at).ok()?;
    let age = Utc::now().signed_duration_since(queued_at.with_timezone(&Utc));
    u64::try_from(age.num_seconds().max(0)).ok()
}

/// Seconds a session has been `running`, from its `started_at` timestamp to now. Returns None
/// if the row is not running or `started_at` is missing/unparseable. A running web task holds a
/// web-lane permit for its whole duration, so a very large age here on a web task is exactly the
/// "stuck Running past budget while still holding a permit" signature the saturation classifier
/// alone misses.
fn running_age_seconds(record: &SessionRecord) -> Option<u64> {
    if record.state != SessionState::Running {
        return None;
    }
    let started_at = record
        .attempt_started_at
        .as_deref()
        .or(record.started_at.as_deref())?;
    let started_at = DateTime::parse_from_rfc3339(started_at).ok()?;
    let age = Utc::now().signed_duration_since(started_at.with_timezone(&Utc));
    u64::try_from(age.num_seconds().max(0)).ok()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SubmitTaskRequest {
    pub provider: ProviderKind,
    pub model: Option<String>,
    /// Caller-owned identity for this logical model turn. It is accepted on roots and follow-ups and
    /// is the authoritative idempotency key used to recover an ambiguous submission response.
    #[serde(default)]
    pub client_turn_id: Option<String>,
    pub prompt: String,
    #[serde(default)]
    pub attachments: Vec<String>,
    #[serde(default)]
    pub intent: Option<String>,
    #[serde(default = "default_one_shot_request")]
    pub one_shot: bool,
    #[serde(default)]
    pub expects_followup: bool,
    /// Stage M: when set, this submit is a FOLLOW-UP that drives the kept-open tab of the named parent
    /// session (by the parent tab's #ckpt nonce) instead of opening a new temp-chat. The follow-up is
    /// accepted atomically under a per-parent single-driver lease (see Registry::accept_followup), and
    /// the FULL secret/upload scan still runs on its prompt/attachments via the SAME runner gate path.
    #[serde(default)]
    pub parent_task_id: Option<String>,
    /// Explicit implement-lease boundary: the workflow task id this submission claims.
    /// Automatic workflow management fills this internally; non-implement intents reject it.
    #[serde(default)]
    pub workflow_task_id: Option<String>,
    /// Per-request override for implement-only automatic workflow management.
    /// `None` inherits `[workflow].auto_manage`; non-implement intents reject it.
    #[serde(default)]
    pub auto_workflow: Option<bool>,
    /// Explicit Developer Mode App binding for this ChatGPT turn. The exact App name is task data, not a built-in product identity.
    /// The prompt mention is UI syntax and is never the authorization source.
    #[serde(default)]
    pub required_app: Option<String>,
}

const IDEMPOTENCY_KEY_MIN_BYTES: usize = 16;
const IDEMPOTENCY_KEY_MAX_BYTES: usize = 128;
const HEADER_CHATGPT_PROJECT_B64: &str = "x-webai-chatgpt-project-b64";

fn validate_required_app(request: &mut SubmitTaskRequest) -> Result<(), ApiError> {
    let Some(raw) = request.required_app.as_deref() else {
        return Ok(());
    };
    let app = raw.trim();
    if request.provider != ProviderKind::Chatgpt {
        return Err(ApiError::bad_request(
            "required_app is valid only for the ChatGPT provider",
        ));
    }
    if app.is_empty() || app.len() > 128 || app.chars().any(char::is_control) {
        return Err(ApiError::bad_request(
            "required_app must contain 1-128 non-control UTF-8 bytes",
        ));
    }
    if request.model.as_deref() != Some("chatgpt-thinking-max") {
        return Err(ApiError::bad_request(
            "required_app requires model=chatgpt-thinking-max",
        ));
    }
    request.required_app = Some(app.to_string());
    Ok(())
}

fn requested_chatgpt_project(
    headers: &HeaderMap,
    provider: ProviderKind,
) -> Result<Option<String>, ApiError> {
    let mut values = headers.get_all(HEADER_CHATGPT_PROJECT_B64).iter();
    let Some(raw) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(ApiError::bad_request(
            "chatgpt project selector must be supplied exactly once",
        ));
    }
    if provider != ProviderKind::Chatgpt {
        return Err(ApiError::bad_request(
            "chatgpt project selection is valid only for the ChatGPT provider",
        ));
    }
    use base64::Engine as _;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw.as_bytes())
        .map_err(|_| ApiError::bad_request("chatgpt project selector is not valid base64url"))?;
    let value = String::from_utf8(decoded)
        .map_err(|_| ApiError::bad_request("chatgpt project selector must be UTF-8"))?;
    let value = value.trim();
    if value.is_empty() || value.len() > 512 || value.chars().any(char::is_control) {
        return Err(ApiError::bad_request(
            "chatgpt project selector must contain 1-512 non-control UTF-8 bytes",
        ));
    }
    if value.contains("://") {
        let url = reqwest::Url::parse(value)
            .map_err(|_| ApiError::bad_request("chatgpt project URL is invalid"))?;
        let valid_path = url
            .path()
            .strip_suffix('/')
            .unwrap_or(url.path())
            .strip_prefix("/g/g-p-")
            .and_then(|rest| rest.strip_suffix("/project"))
            .is_some_and(|id| {
                !id.is_empty()
                    && id
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            });
        if url.scheme() != "https"
            || url.host_str() != Some("chatgpt.com")
            || url.port().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || !valid_path
        {
            return Err(ApiError::bad_request(
                "--project URL must be a canonical https://chatgpt.com/g/g-p-.../project URL",
            ));
        }
    } else if value.len() > 256 {
        return Err(ApiError::bad_request(
            "chatgpt project name must be at most 256 UTF-8 bytes",
        ));
    }
    Ok(Some(value.to_string()))
}

fn validate_idempotency_key(key: &str) -> Result<(), ApiError> {
    if !(IDEMPOTENCY_KEY_MIN_BYTES..=IDEMPOTENCY_KEY_MAX_BYTES).contains(&key.len())
        || !key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:".contains(&byte))
    {
        return Err(ApiError::bad_request(format!(
            "idempotency key must be {IDEMPOTENCY_KEY_MIN_BYTES}-{IDEMPOTENCY_KEY_MAX_BYTES} ASCII letters, digits, '-', '_', '.', or ':'"
        )));
    }
    Ok(())
}

fn submission_idempotency(
    headers: &HeaderMap,
    request: &SubmitTaskRequest,
    chatgpt_project: Option<&str>,
) -> Result<Option<(String, String)>, ApiError> {
    let mut values = headers.get_all(wire::HEADER_IDEMPOTENCY_KEY).iter();
    let header_key = values
        .next()
        .map(|value| {
            value
                .to_str()
                .map(str::to_string)
                .map_err(|_| ApiError::bad_request("idempotency key must be ASCII"))
        })
        .transpose()?;
    if values.next().is_some() {
        return Err(ApiError::bad_request(
            "submit must carry exactly one idempotency key",
        ));
    }
    let body_key = request
        .client_turn_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let (Some(header), Some(body)) = (header_key.as_deref(), body_key) {
        if header != body {
            return Err(ApiError::bad_request(
                "client_turn_id and idempotency header must match when both are supplied",
            ));
        }
    }
    let Some(key) = body_key.or(header_key.as_deref()) else {
        return Ok(None);
    };
    validate_idempotency_key(key)?;
    if request.workflow_task_id.is_some() {
        return Err(ApiError::bad_request(
            "client_turn_id cannot be combined with a workflow-bound task id",
        ));
    }

    let mut canonical_value = serde_json::to_value(request)
        .map_err(|err| ApiError::internal(format!("failed to normalize submission: {err}")))?;
    canonical_value["client_turn_id"] = serde_json::Value::String(key.to_string());
    if let Some(project) = chatgpt_project {
        canonical_value["chatgpt_project"] = serde_json::Value::String(project.to_string());
    }
    let canonical = serde_json::to_vec(&canonical_value)
        .map_err(|err| ApiError::internal(format!("failed to fingerprint submission: {err}")))?;
    let request_sha256 = format!("{:x}", Sha256::digest(canonical));
    Ok(Some((key.to_string(), request_sha256)))
}

fn authorize_connector_intermediate(
    state: &AppState,
    headers: &HeaderMap,
    request: &SubmitTaskRequest,
) -> Result<(), ApiError> {
    let requested = request.model.as_deref() == Some("chatgpt-thinking-max");
    let mut values = headers
        .get_all(wire::HEADER_CONNECTOR_INTERMEDIATE_CAPABILITY)
        .iter();
    let first = values.next();
    if !requested {
        if first.is_some() {
            return Err(ApiError::bad_request(
                "connector intermediate capability is valid only for chatgpt-thinking-max",
            ));
        }
        return Ok(());
    }
    if request.provider != ProviderKind::Chatgpt {
        return Err(ApiError::bad_request(
            "chatgpt-thinking-max is valid only for the ChatGPT provider",
        ));
    }
    let Some(value) = first else {
        return Err(ApiError::unauthorized(
            "missing connector intermediate capability",
        ));
    };
    if values.next().is_some() {
        return Err(ApiError::unauthorized(
            "multiple connector intermediate capabilities are not allowed",
        ));
    }
    let token = value
        .to_str()
        .map_err(|_| ApiError::unauthorized("invalid connector intermediate capability"))?;
    TaskCapability::verify(
        &state.signing_key,
        token,
        wire::CONNECTOR_INTERMEDIATE_AUDIENCE,
        unix_now(),
    )
    .map_err(|_| ApiError::unauthorized("invalid connector intermediate capability"))
}

#[derive(Debug, Serialize)]
pub struct SubmitTaskResponse {
    pub task_id: String,
    pub client_turn_id: Option<String>,
    pub request_sha256: Option<String>,
    pub provider: ProviderKind,
    pub model: Option<String>,
    pub status: SessionState,
    pub queued_at: String,
    pub capability: String,
}

#[derive(Debug, Deserialize)]
struct RecoverSubmissionRequest {
    #[serde(alias = "client_turn_id")]
    idempotency_key: String,
    request_sha256: String,
}

async fn recover_submission(
    State(state): State<AppState>,
    Json(request): Json<RecoverSubmissionRequest>,
) -> Result<Json<SubmitTaskResponse>, ApiError> {
    validate_idempotency_key(&request.idempotency_key)?;
    if request.request_sha256.len() != 64
        || !request
            .request_sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(ApiError::bad_request(
            "request_sha256 must be exactly 64 hexadecimal characters",
        ));
    }
    let request_sha256 = request.request_sha256.to_ascii_lowercase();
    let session = state
        .registry
        .recover_idempotent_session(&request.idempotency_key, &request_sha256)?;
    let capability = TaskCapability::mint(
        &state.signing_key,
        &session.id,
        capability_ttl(
            &state.config,
            session.provider,
            !session.one_shot || session.expects_followup,
        ),
    );
    Ok(Json(SubmitTaskResponse {
        task_id: session.id,
        client_turn_id: Some(request.idempotency_key),
        request_sha256: Some(request_sha256),
        provider: session.provider,
        model: session.model_alias,
        status: session.state,
        queued_at: session.queued_at,
        capability,
    }))
}

async fn submit_task(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(mut request): Json<SubmitTaskRequest>,
) -> Result<impl IntoResponse, ApiError> {
    if request.prompt.trim().is_empty() {
        return Err(ApiError::bad_request("prompt must not be empty"));
    }
    validate_required_app(&mut request)?;
    let chatgpt_project = requested_chatgpt_project(&headers, request.provider)?;

    // Classify intent: missing => implement (lease-required); unknown => 400.
    let parsed_intent =
        ParsedIntent::parse(&request.intent).map_err(|e| ApiError::bad_request(e.to_string()))?;
    let workflow_lease = headers
        .get(wire::HEADER_WORKFLOW_LEASE)
        .and_then(|v| v.to_str().ok());

    if !matches!(parsed_intent, ParsedIntent::Implement)
        && (workflow_lease.is_some()
            || request.workflow_task_id.is_some()
            || request.auto_workflow.is_some())
    {
        return Err(ApiError::bad_request(
            "workflow options are valid only for implement intent",
        ));
    }
    authorize_connector_intermediate(&state, &headers, &request)?;
    let idempotency = submission_idempotency(&headers, &request, chatgpt_project.as_deref())?;

    // FOLD/Defect 2: a follow-up drives an EXISTING task's tab => require that task's capability.
    if let Some(parent_id) = request.parent_task_id.as_deref() {
        let cap = headers
            .get(wire::HEADER_TASK_CAPABILITY)
            .and_then(|v| v.to_str().ok());
        let Some(cap) = cap else {
            return Err(ApiError::unauthorized("missing parent task capability"));
        };
        if !task_capability_authorizes(&state, cap, parent_id, unix_now()) {
            return Err(ApiError::unauthorized("invalid parent task capability"));
        }
    }

    // An enforced implementation transition must be a ROOT task. Follow-ups use ask + the
    // parent capability and never create or advance a workflow.
    // submission. A follow-up drives an already-accepted tab/task conversation; letting it
    // consume a fresh transition lease would create/spawn transition work while skipping the
    // accept boundary (no task-id binding, no machine advance) — reintroducing R1-f1/f2 on the
    // follow-up path. Reject BEFORE the lease gate so a rejected follow-up never burns a lease.
    if state.workflow_registry.is_some()
        && request.parent_task_id.is_some()
        && parsed_intent.requires_lease()
    {
        return Err(ApiError::forbidden(
            "workflow transition submissions must be root tasks when workflow enforcement is active",
        ));
    }

    // Workflow lease gate for implement only. When configured, a caller without an explicit
    // lease receives an internally-created one-shot workflow; callers can opt out per request.
    // In enforce mode (`workflow_registry` present), a verified ROOT submission is additionally
    // bound to the workflow: the lease's task_id must equal the submission's declared
    // `workflow_task_id`, the id is durably reserved, and the machine advances to the running
    // phase BEFORE the task is created/spawned — so the returned task is the lease's task and a
    // second lease for the same stage/attempt cannot also be accepted (review R1-f1/f2).
    let mut bound_task_id: Option<String> = None;
    // The machine resolved (by `lease.workflow_id`) at the accept boundary, carried to the
    // rollback path below so a registry-insert failure rolls back the SAME machine.
    let mut resolved_machine: Option<Arc<WorkflowMachine>> = None;
    if parsed_intent.requires_lease() && state.workflow_registry.is_none() {
        if let Some(lease) = workflow_lease {
            state
                .lease_verifier
                .verify(lease, &request.intent, unix_now())
                .map_err(|_| ApiError::forbidden("invalid workflow lease"))?;
        }
    }
    if let Some(workflow_registry) = state
        .workflow_registry
        .as_ref()
        .filter(|_| parsed_intent.requires_lease())
    {
        let (verified, machine) = if let Some(lease) = workflow_lease {
            let verified = state
                .lease_verifier
                .verify(lease, &request.intent, unix_now())
                .map_err(|_| ApiError::forbidden("invalid workflow lease"))?;
            let machine = workflow_registry
                .get_existing(&verified.claims.workflow_id)
                .map_err(|_| ApiError::internal("workflow store error"))?
                .ok_or_else(|| ApiError::forbidden("invalid workflow lease"))?;
            (verified, machine)
        } else {
            let auto_manage = request
                .auto_workflow
                .unwrap_or(state.config.workflow.auto_manage);
            if !auto_manage {
                return Err(ApiError::forbidden(
                    "workflow lease required because automatic workflow management is disabled",
                ));
            }
            create_auto_implement_workflow(&state, &mut request)?
        };
        // Bind only ROOT submissions; a follow-up reuses a parent task that already advanced
        // the workflow, and is authorized by the parent task capability checked above.
        if request.parent_task_id.is_none() {
            bound_task_id = accept_workflow_transition(&machine, &verified, &request)?;
            resolved_machine = Some(machine);
        }
    }

    let intent = request.intent.clone();
    let queue_group_hint = request.parent_task_id.clone().or_else(|| {
        resolved_machine
            .as_ref()
            .map(|machine| machine.snapshot().workflow_id)
    });
    // Capture content-free metadata BEFORE the prompt/attachments move into the session. We log only
    // byte/count metadata, never the prompt text or attachment names/paths.
    let prompt_bytes = request.prompt.len();
    let attachment_count = request.attachments.len();
    let new_session = NewSession {
        provider: request.provider,
        model_alias: request.model.clone(),
        prompt: request.prompt,
        attachments: request.attachments,
        one_shot: request.one_shot,
        expects_followup: request.expects_followup,
        parent_task_id: request.parent_task_id.clone(),
    };
    let idempotent_mini_retry_reconstructable = idempotency.as_ref().map(|_| {
        crate::provider::chatgpt::mini_retry_context_is_reconstructable(
            &new_session.prompt,
            false,
            &[],
        )
    });
    let (session, created) = match request.parent_task_id.as_deref() {
        // Stage M: a follow-up REUSES a parent's kept-open tab. It is accepted atomically under a
        // per-parent single-driver lease (Registry::accept_followup) which, in ONE lock, verifies the
        // parent is a reusable web tab with no in-flight follow-up, inserts this child, and extends the
        // parent's tab deadline so a sweep won't reclaim the in-use tab. A second concurrent follow-up
        // for the same parent loses the lease and is rejected here (mapped to 409/4xx below). The
        // follow-up reuses the parent tab instead of opening a fresh one. Upload policy is still
        // derived from the request's temporary/persistent mode by the provider task JSON.
        Some(parent_id) => {
            // Extend the parent tab using the FOLLOW-UP grace window (the parent now expects another
            // turn). compute_tab_deadline with expects_followup=true selects the longer grace.
            let parent_deadline = compute_tab_deadline_rfc3339(
                SystemTime::now(),
                false,
                true,
                Duration::from_secs(
                    state
                        .config
                        .retention
                        .tab_reclaim_minutes
                        .saturating_mul(60),
                ),
                Duration::from_secs(
                    state
                        .config
                        .retention
                        .tab_followup_grace_minutes
                        .saturating_mul(60),
                ),
            );
            match idempotency.as_ref() {
                Some((key, request_sha256)) => match state
                    .registry
                    .accept_followup_idempotent(
                        parent_id,
                        key,
                        request_sha256,
                        new_session,
                        &parent_deadline,
                    )
                    .map_err(map_followup_error)?
                {
                    IdempotentSessionCreate::Created(session) => (session, true),
                    IdempotentSessionCreate::Existing(session) => (session, false),
                },
                None => {
                    let session = state
                        .registry
                        .accept_followup(parent_id, new_session, &parent_deadline)
                        .map_err(map_followup_error)?;
                    (session, true)
                }
            }
        }
        None => match bound_task_id {
            // Enforce mode: create the session with EXACTLY the lease's task id, so the returned
            // task is provably the one the lease authorized. R2-3: if the registry insert fails
            // AFTER the workflow already advanced to an in-flight phase, roll back the unspawned
            // accept so a synchronous API failure does not wedge the workflow in
            // StageImplRunning/StageReviewRunning with no task.
            Some(id) => match state
                .registry
                .create_session_with_id(id.clone(), new_session)
            {
                Ok(session) => (session, true),
                Err(err) => {
                    if let Some(machine) = resolved_machine.as_ref() {
                        if let Err(rollback_err) = machine.rollback_unspawned_accept(
                            &id,
                            "registry create_session_with_id failed after workflow accept",
                        ) {
                            error!(
                                workflow_task_id = %id,
                                error = %rollback_err,
                                "failed to roll back workflow accept after registry create failure"
                            );
                        }
                    }
                    return Err(err.into());
                }
            },
            None => match idempotency.as_ref() {
                Some((key, request_sha256)) => match state.registry.create_session_idempotent(
                    key,
                    request_sha256,
                    intent.as_deref(),
                    idempotent_mini_retry_reconstructable.unwrap_or(true),
                    new_session,
                )? {
                    IdempotentSessionCreate::Created(session) => (session, true),
                    IdempotentSessionCreate::Existing(session) => (session, false),
                },
                None => (state.registry.create_session(new_session)?, true),
            },
        },
    };
    if created {
        state
            .registry
            .set_chatgpt_project(&session.id, chatgpt_project.as_deref())?;
        state
            .registry
            .set_required_app(&session.id, request.required_app.as_deref())?;
    }
    if !created {
        let capability = TaskCapability::mint(
            &state.signing_key,
            &session.id,
            capability_ttl(
                &state.config,
                session.provider,
                !session.one_shot || session.expects_followup,
            ),
        );
        return Ok((
            StatusCode::OK,
            Json(SubmitTaskResponse {
                task_id: session.id,
                client_turn_id: idempotency.as_ref().map(|(key, _)| key.clone()),
                request_sha256: idempotency.as_ref().map(|(_, digest)| digest.clone()),
                provider: session.provider,
                model: session.model_alias,
                status: session.state,
                queued_at: session.queued_at,
                capability,
            }),
        ));
    }
    let prior_turns = if session.parent_task_id.is_some() {
        match state.registry.conversation_turns_before(&session.id) {
            Ok(turns) => turns,
            Err(err) => {
                state
                    .persist_error_terminal(
                        &session.id,
                        "conversation_context",
                        format!("failed to inspect prior conversation state: {err}"),
                        None,
                    )
                    .await;
                if let Some(machine) = resolved_machine.as_ref() {
                    let _ = machine.rollback_unspawned_accept(
                        &session.id,
                        "conversation context inspection failed before spawn",
                    );
                }
                return Err(err.into());
            }
        }
    } else {
        Vec::new()
    };
    let mini_retry_reconstructable =
        crate::provider::chatgpt::mini_retry_context_is_reconstructable(
            &session.prompt,
            session.parent_task_id.is_some(),
            &prior_turns,
        );
    let queue_group_id = queue_group_hint.as_deref().unwrap_or(&session.id);
    let session = match state.registry.configure_dispatch(
        &session.id,
        intent.as_deref(),
        queue_group_id,
        mini_retry_reconstructable,
    ) {
        Ok(configured) => configured,
        Err(err) => {
            state
                .persist_error_terminal(
                    &session.id,
                    "dispatch_metadata",
                    format!("failed to persist dispatch metadata: {err}"),
                    None,
                )
                .await;
            if let Some(machine) = resolved_machine.as_ref() {
                let _ = machine.rollback_unspawned_accept(
                    &session.id,
                    "dispatch metadata persistence failed before spawn",
                );
            }
            return Err(err.into());
        }
    };
    // Persistent, append-only, owner-readable metadata audit (one line at submit). Sanitized via
    // gate; carries NO prompt/attachment content. Terminal audit is emitted centrally in the
    // registry terminal transitions (mark_done/mark_error) so it covers dispatch AND recovery.
    state.audit.submit(
        &session.id,
        session.provider,
        session.state,
        prompt_bytes,
        attachment_count,
    );
    update_dispatch_snapshot(&state.dispatch, |d| {
        d.last_submitted_at = Some(rfc3339(SystemTime::now()));
    });
    // Cheap, content-free increment: we count accepted submissions only, never the prompt or
    // attachments. Synchronous closure → the local-recorder guard never spans an await.
    state
        .metrics
        .with(|| counter!(METRIC_SUBMISSIONS_TOTAL).increment(1));
    state.spawn_session(session.clone(), intent);
    let capability = TaskCapability::mint(
        &state.signing_key,
        &session.id,
        capability_ttl(
            &state.config,
            session.provider,
            !session.one_shot || session.expects_followup,
        ),
    );
    Ok((
        StatusCode::CREATED,
        Json(SubmitTaskResponse {
            task_id: session.id,
            client_turn_id: idempotency.as_ref().map(|(key, _)| key.clone()),
            request_sha256: idempotency.as_ref().map(|(_, digest)| digest.clone()),
            provider: session.provider,
            model: session.model_alias,
            status: session.state,
            queued_at: session.queued_at,
            capability,
        }),
    ))
}

async fn get_task(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<SessionRecord>, ApiError> {
    Ok(Json(state.registry.get(&id)?))
}

/// Task-client `/v1/tasks/{id}/status`: a minimal, content-free projection (no prompt /
/// out_dir / result_text). The full `SessionRecord` is operator-only via `get_task`.
#[derive(Debug, Serialize)]
pub struct TaskStatusResponse {
    pub task_id: String,
    pub state: String,
    pub terminal: bool,
}

fn task_client_status(session: &SessionRecord) -> String {
    if session.state != SessionState::Running || session.provider != ProviderKind::Chatgpt {
        return session.state.to_string();
    }
    let Some(out_dir) = session.out_dir.as_deref() else {
        return "starting".to_string();
    };
    match crate::provider::chatgpt::read_runner_status_blocking(std::path::Path::new(out_dir)) {
        // The runner's terminal file is attempt-local.  In particular, a typed pre-submit
        // failure can be archived and retried while the durable session is still Running.
        // Publishing that transient `error`/`cancelled` (or an early `done`) through the task
        // result endpoint makes clients stop polling before the provider retry loop settles.
        // Only the registry owns the task-level terminal transition; until it is persisted,
        // expose the short hand-off window as `finalizing`.
        Ok(Some(status))
            if matches!(
                status.status.trim(),
                "error" | "cancelled" | "done" | "confirmed" | "reaped"
            ) =>
        {
            "finalizing".to_string()
        }
        Ok(Some(status)) if !status.status.trim().is_empty() => status.status,
        _ => "starting".to_string(),
    }
}

async fn task_status(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<TaskStatusResponse>, ApiError> {
    let r = state.registry.get(&id)?;
    let client_state = task_client_status(&r);
    Ok(Json(TaskStatusResponse {
        task_id: r.id,
        state: client_state,
        terminal: r.state.is_terminal(),
    }))
}

#[derive(Debug, Serialize)]
pub struct TaskResultObject {
    pub object_id: String,
    pub filename: String,
    pub media_type: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub assistant_turn_id: String,
    pub download_url: String,
}

#[derive(Debug, Serialize)]
pub struct ConversationHandle {
    pub url: String,
    pub title: String,
    pub verified: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct TaskModelBindingEvidence {
    pub requested_model_profile: String,
    pub effective_model_profile: String,
    pub model_fallback: bool,
    pub activity_verified: bool,
    pub provenance: String,
}

#[derive(Debug, Serialize)]
pub struct TaskResultResponse {
    pub task_id: String,
    pub status: String,
    pub provider: ProviderKind,
    pub model_alias: Option<String>,
    pub result_role: ResultRole,
    pub outcome: Option<TaskOutcome>,
    pub model_id: Option<String>,
    pub result_text: Option<String>,
    pub error_kind: Option<String>,
    pub error_message: Option<String>,
    pub out_dir: Option<String>,
    pub objects: Vec<TaskResultObject>,
    pub app_binding: Option<RunnerAppBindingEvidence>,
    pub model_binding: Option<TaskModelBindingEvidence>,
    pub conversation_handle: Option<ConversationHandle>,
}

struct ValidatedResultObject {
    public: TaskResultObject,
    path: PathBuf,
    bytes: Vec<u8>,
}

fn safe_result_object_filename(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 240
        && value.bytes().enumerate().all(|(index, byte)| {
            byte.is_ascii_alphanumeric() || (index > 0 && matches!(byte, b'.' | b'_' | b'-'))
        })
}

fn safe_assistant_turn_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value.bytes().enumerate().all(|(index, byte)| {
            byte.is_ascii_alphanumeric() || (index > 0 && matches!(byte, b'.' | b'_' | b':' | b'-'))
        })
}

fn conversation_handle_from_status(
    status: &crate::provider::chatgpt::RunnerStatus,
) -> Option<ConversationHandle> {
    let url = status.conversation_url.as_deref()?.trim();
    let title = status.conversation_title.as_deref()?.trim();
    if url.len() > 2048
        || title.is_empty()
        || title.len() > 512
        || !url.starts_with("https://")
        || url.chars().any(char::is_control)
        || title.chars().any(char::is_control)
    {
        return None;
    }
    Some(ConversationHandle {
        url: url.to_string(),
        title: title.to_string(),
        verified: status.conversation_verified.unwrap_or(false),
    })
}

async fn validated_result_objects(
    session: &SessionRecord,
) -> Result<(Vec<ValidatedResultObject>, Option<ConversationHandle>), ApiError> {
    if !session.provider.is_web() {
        return Ok((Vec::new(), None));
    }
    let Some(out_dir) = session.out_dir.as_deref() else {
        return Ok((Vec::new(), None));
    };
    let status = read_runner_status(FsPath::new(out_dir))
        .await
        .map_err(|_| ApiError::internal("task result metadata is unreadable"))?;
    let Some(status) = status else {
        return Ok((Vec::new(), None));
    };
    let conversation_handle = conversation_handle_from_status(&status);
    let raw_objects = status.result_objects.unwrap_or_default();
    if raw_objects.is_empty() {
        return Ok((Vec::new(), conversation_handle));
    }
    let downloads_root = tokio::fs::canonicalize(FsPath::new(out_dir).join("downloads"))
        .await
        .map_err(|_| ApiError::internal("task result object root is unavailable"))?;
    let status_turn_id = status.assistant_turn_id.as_deref().unwrap_or("");
    let mut seen = HashSet::new();
    let mut validated = Vec::with_capacity(raw_objects.len());
    for object in raw_objects {
        let RunnerResultObject {
            filename,
            media_type,
            size_bytes,
            sha256,
            assistant_turn_id,
            path,
        } = object;
        if !safe_result_object_filename(&filename)
            || !seen.insert(filename.to_ascii_lowercase())
            || media_type.is_empty()
            || media_type.len() > 128
            || media_type.bytes().any(|byte| byte.is_ascii_control())
            || !safe_assistant_turn_id(&assistant_turn_id)
            || assistant_turn_id != status_turn_id
            || sha256.len() != 64
            || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(ApiError::internal("task result object metadata is invalid"));
        }
        let canonical = tokio::fs::canonicalize(&path)
            .await
            .map_err(|_| ApiError::internal("task result object is unavailable"))?;
        if canonical.parent() != Some(downloads_root.as_path())
            || canonical.file_name().and_then(|value| value.to_str()) != Some(filename.as_str())
        {
            return Err(ApiError::internal(
                "task result object escaped its task directory",
            ));
        }
        let bytes = tokio::fs::read(&canonical)
            .await
            .map_err(|_| ApiError::internal("task result object is unreadable"))?;
        let actual_sha256 = format!("{:x}", Sha256::digest(&bytes));
        if bytes.len() as u64 != size_bytes || !actual_sha256.eq_ignore_ascii_case(&sha256) {
            return Err(ApiError::internal(
                "task result object integrity check failed",
            ));
        }
        validated.push(ValidatedResultObject {
            public: TaskResultObject {
                object_id: actual_sha256.clone(),
                filename: filename.clone(),
                media_type,
                size_bytes,
                sha256: actual_sha256,
                assistant_turn_id,
                download_url: format!("/v1/tasks/{}/objects/{filename}", session.id),
            },
            path: canonical,
            bytes,
        });
    }
    Ok((validated, conversation_handle))
}

async fn validated_task_app_binding(
    session: &SessionRecord,
    required_app: Option<&str>,
) -> Result<Option<RunnerAppBindingEvidence>, ApiError> {
    let Some(required_app) = required_app else {
        return Ok(None);
    };
    if !session.is_finished() || session.state != SessionState::Done {
        return Ok(None);
    }
    if session.provider != ProviderKind::Chatgpt {
        return Err(ApiError::internal(
            "persisted task App requirement is unsupported",
        ));
    }
    let out_dir = session
        .out_dir
        .as_deref()
        .ok_or_else(|| ApiError::internal("required App result has no runner output directory"))?;
    let status = read_runner_status(FsPath::new(out_dir))
        .await
        .map_err(|_| ApiError::internal("required App result metadata is unreadable"))?
        .ok_or_else(|| ApiError::internal("required App result metadata is missing"))?;
    let binding = status
        .app_binding
        .ok_or_else(|| ApiError::internal("required App result has no App binding evidence"))?;
    let assistant_turn_id = status
        .assistant_turn_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| ApiError::internal("required App result has no assistant turn id"))?;
    let exact = binding.schema_version == 1
        && binding.required_app == required_app
        && binding.requested_apps.len() == 1
        && binding.requested_apps[0] == required_app
        && binding.selected_apps.len() == 1
        && binding.selected_apps[0] == required_app
        && binding.selection_verified
        && binding.assistant_turn_id == assistant_turn_id
        && binding.selection_evidence_sha256.len() == 64
        && binding
            .selection_evidence_sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if !exact {
        return Err(ApiError::internal(
            "required App result binding is stale, cross-turn, or malformed",
        ));
    }
    Ok(Some(binding))
}

fn exact_task_model_binding(status: &RunnerStatus) -> Option<TaskModelBindingEvidence> {
    let requested = status.requested_model_profile.as_deref().unwrap_or("");
    let effective = status.effective_model_profile.as_deref().unwrap_or("");
    let provenance = status.provenance.as_deref().unwrap_or("");
    // Completion-time Activity UI is provenance, not the routing authority. Missing Activity
    // evidence is recorded as `unverified`; it is not proof of mini/fallback and must not erase a
    // task-bound answer when pre-submit routing, effective profile, and fallback state all agree.
    // Explicit mismatch or any fallback still fails closed.
    let accepted_provenance = matches!(provenance, "xhigh_verified" | "unverified");
    let exact = requested == "chatgpt-thinking-max"
        && effective == "chatgpt-thinking-max"
        && status.model_fallback == Some(false)
        && status.model_fallback_reason.is_none()
        && accepted_provenance;
    exact.then(|| TaskModelBindingEvidence {
        requested_model_profile: requested.to_string(),
        effective_model_profile: effective.to_string(),
        model_fallback: false,
        activity_verified: status.activity_verified == Some(true),
        provenance: provenance.to_string(),
    })
}

async fn validated_task_model_binding(
    session: &SessionRecord,
    required_app: Option<&str>,
) -> Result<Option<TaskModelBindingEvidence>, ApiError> {
    let Some(_required_app) = required_app else {
        return Ok(None);
    };
    if !session.is_finished() || session.state != SessionState::Done {
        return Ok(None);
    }
    if session.provider != ProviderKind::Chatgpt {
        return Err(ApiError::internal(
            "persisted task model requirement is unsupported",
        ));
    }
    let out_dir = session.out_dir.as_deref().ok_or_else(|| {
        ApiError::internal("required XHigh result has no runner output directory")
    })?;
    let status = read_runner_status(FsPath::new(out_dir))
        .await
        .map_err(|_| ApiError::internal("required XHigh result metadata is unreadable"))?
        .ok_or_else(|| ApiError::internal("required XHigh result metadata is missing"))?;
    exact_task_model_binding(&status).map(Some).ok_or_else(|| {
        ApiError::internal("required XHigh result binding is missing, fallback, or unverified")
    })
}

async fn get_result(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<TaskResultResponse>, ApiError> {
    let session = state.registry.get(&id)?;
    let result_role = state
        .registry
        .expected_result_contract(&session.id)?
        .result_role;
    let outcome = session.terminal_outcome();
    let client_status = task_client_status(&session);
    let (objects, conversation_handle) = validated_result_objects(&session).await?;
    let required_app = state.registry.required_app(&session.id)?;
    let app_binding = validated_task_app_binding(&session, required_app.as_deref()).await?;
    let model_binding = validated_task_model_binding(&session, required_app.as_deref()).await?;
    Ok(Json(TaskResultResponse {
        task_id: session.id,
        status: client_status,
        provider: session.provider,
        model_alias: session.model_alias,
        result_role,
        outcome,
        model_id: session.model_id,
        result_text: session.result_text,
        error_kind: session.error_kind,
        error_message: bound_error_message(session.error_message),
        out_dir: session.out_dir,
        objects: objects.into_iter().map(|object| object.public).collect(),
        app_binding,
        model_binding,
        conversation_handle,
    }))
}

async fn download_result_object(
    State(state): State<AppState>,
    Path((id, filename)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    if !safe_result_object_filename(&filename) {
        return Err(ApiError::not_found("task result object not found"));
    }
    let session = state.registry.get(&id)?;
    let (objects, _) = validated_result_objects(&session).await?;
    let object = objects
        .into_iter()
        .find(|object| object.public.filename == filename)
        .ok_or_else(|| ApiError::not_found("task result object not found"))?;
    let content_type = HeaderValue::from_str(&object.public.media_type)
        .map_err(|_| ApiError::internal("task result object media type is invalid"))?;
    let content_disposition = HeaderValue::from_str(&format!(
        "attachment; filename=\"{}\"",
        object.public.filename
    ))
    .map_err(|_| ApiError::internal("task result object filename is invalid"))?;
    let etag = HeaderValue::from_str(&format!("\"{}\"", object.public.sha256))
        .map_err(|_| ApiError::internal("task result object digest is invalid"))?;
    let mut response = Response::new(Body::from(object.bytes));
    *response.status_mut() = StatusCode::OK;
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, content_type);
    response
        .headers_mut()
        .insert(header::CONTENT_DISPOSITION, content_disposition);
    response.headers_mut().insert(header::ETAG, etag);
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, immutable"),
    );
    response.headers_mut().insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&object.public.size_bytes.to_string())
            .map_err(|_| ApiError::internal("task result object size is invalid"))?,
    );
    let _ = object.path;
    Ok(response)
}

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    pub limit: Option<usize>,
    pub provider: Option<String>,
    pub state: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ListTasksResponse {
    pub tasks: Vec<SessionRecord>,
}

async fn list_tasks(
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> Result<Json<ListTasksResponse>, ApiError> {
    let provider = parse_optional_provider(query.provider)?;
    let state_filter = parse_optional_state(query.state)?;
    let tasks = state
        .registry
        .list(query.limit.unwrap_or(50), provider, state_filter)?;
    Ok(Json(ListTasksResponse { tasks }))
}

#[derive(Debug, Serialize)]
pub struct ConfirmDoneAck {
    pub task_id: String,
    pub state: SessionState,
    pub reaped: bool,
}

async fn confirm_done(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ConfirmDoneAck>, ApiError> {
    state.reaper.confirm_done(&id).await?;
    let session = state.registry.get(&id)?;
    Ok(Json(ConfirmDoneAck {
        task_id: session.id,
        state: session.state,
        reaped: session.state == SessionState::Reaped,
    }))
}

#[derive(Debug, Serialize)]
pub struct KeepOpenAck {
    pub task_id: String,
    pub tab_deadline: String,
}

async fn keep_open(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<KeepOpenAck>, ApiError> {
    let current = state.registry.get(&id)?;
    if !current.provider.is_web() {
        return Err(ApiError::bad_request(
            "keep-open is only valid for web-provider sessions",
        ));
    }
    if current.parent_task_id.is_some()
        || current.terminal_outcome() != Some(TaskOutcome::Success)
        || !matches!(current.state, SessionState::Done | SessionState::Confirmed)
        || current.tab_state != TabState::Open
    {
        return Err(ApiError::bad_request(
            "keep-open requires a settled root session with an Open owned tab",
        ));
    }
    if !state.reaper.owned_root_tab_is_live(&current).await? {
        return Err(ApiError::bad_request(
            "keep-open requires exactly one live tab carrying the root's recorded nonce",
        ));
    }
    let deadline = compute_tab_deadline_rfc3339(
        SystemTime::now(),
        false,
        true,
        Duration::from_secs(
            state
                .config
                .retention
                .tab_reclaim_minutes
                .saturating_mul(60),
        ),
        Duration::from_secs(
            state
                .config
                .retention
                .tab_followup_grace_minutes
                .saturating_mul(60),
        ),
    );
    let session = state
        .registry
        .extend_reusable_root_tab_deadline(&id, deadline.clone())
        .map_err(|err| ApiError::bad_request(err.to_string()))?;
    Ok(Json(KeepOpenAck {
        task_id: session.id,
        tab_deadline: deadline,
    }))
}

async fn reap_sweep(State(state): State<AppState>) -> Result<Json<ReapSweepReport>, ApiError> {
    Ok(Json(state.reaper.sweep_retention().await?))
}

async fn tab_sweep(State(state): State<AppState>) -> Result<Json<TabSweepReport>, ApiError> {
    Ok(Json(state.reaper.sweep_tabs().await?))
}

async fn orphan_tab_sweep(
    State(state): State<AppState>,
) -> Result<Json<OrphanTabSweepReport>, ApiError> {
    Ok(Json(state.reaper.sweep_orphan_tabs().await?))
}

// ---- S6 workflow driver (operator-authenticated) ---------------------------
//
// These two operator endpoints are the in-process *driver* that advances the SAME
// `WorkflowMachine` the `WorkflowLeaseVerifier` reads at the accept boundary. Without a
// driver, an enforced workflow would sit at `Draft` forever and EVERY implement lease
// would be rejected (the cutover blocker recorded in D44). The driver lets a workflow
// legitimately reach `StageReady` so a matching implement lease is accepted. The surface
// is operator-authenticated + fail-closed (it rides `operator_routes`); when the daemon
// is on the default cooperative path (`workflow.enforce = false`) there is no machine and
// both endpoints return 503. Honesty (D8): the lease key is same-uid readable, so this
// closes anonymous + accidental bypass and provides audit — it is not cryptographic
// non-mintability against a malicious same-uid actor.

/// Map a workflow state-machine error to an HTTP status. Phase/stage/drift/receipt errors
/// are 409 (the caller's view is stale or the transition is out of order); a missing
/// workflow is 503; a store error is 500. This surface is operator-only and the messages
/// carry no secrets.
fn machine_error_to_api(e: MachineError) -> ApiError {
    match e {
        MachineError::NoActiveWorkflow => {
            ApiError::service_unavailable("workflow enforcement is not active")
        }
        MachineError::Store(_) => ApiError::internal("workflow store error"),
        other => ApiError::conflict(other.to_string()),
    }
}

const MAX_WORKFLOW_TASK_ID_LEN: usize = 128;

/// R2-2: validate a lease-bound workflow task id BEFORE it is reserved or used as a registry
/// primary key / out_dir component. The store's `guard_component` already rejects path
/// traversal, but this returns the correct 400 for malformed CLIENT input (vs a 500 from the
/// store layer) and rejects it before any workflow mutation/reservation, with a strict charset
/// matching the generated `task-<uuid>` shape.
fn validate_workflow_task_id(id: &str) -> Result<(), ApiError> {
    let valid = !id.is_empty()
        && id.len() <= MAX_WORKFLOW_TASK_ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if valid {
        Ok(())
    } else {
        Err(ApiError::bad_request(
            "workflow_task_id must be 1..=128 ASCII [A-Za-z0-9_-] characters",
        ))
    }
}

const AUTO_WORKFLOW_PREFIX: &str = "auto_impl_";

fn auto_workflow_id_for_task(task_id: &str) -> String {
    format!("{AUTO_WORKFLOW_PREFIX}{task_id}")
}

fn finish_auto_workflow(state: &AppState, task_id: &str, succeeded: bool) {
    let Some(registry) = state.workflow_registry.as_ref() else {
        return;
    };
    let workflow_id = auto_workflow_id_for_task(task_id);
    let Ok(Some(machine)) = registry.get_existing(&workflow_id) else {
        return;
    };
    match machine.complete_auto_implement(task_id, succeeded) {
        Ok(true) => {
            if let Err(err) = registry.archive(&workflow_id) {
                warn!(task_id = %task_id, workflow_id = %workflow_id, error = %err, "failed to archive automatic implement workflow");
            }
        }
        Ok(false) => {}
        Err(err) => {
            warn!(
                task_id = %task_id,
                workflow_id = %workflow_id,
                error = %err,
                "failed to finish automatic implement workflow"
            );
        }
    }
}

fn create_auto_implement_workflow(
    state: &AppState,
    request: &mut SubmitTaskRequest,
) -> Result<(VerifiedLease, Arc<WorkflowMachine>), ApiError> {
    if request.workflow_task_id.is_some() {
        return Err(ApiError::bad_request(
            "workflow_task_id requires an explicit lease; omit it for automatic workflow management",
        ));
    }
    let registry = state
        .workflow_registry
        .as_ref()
        .ok_or_else(|| ApiError::internal("workflow registry is unavailable"))?;
    let task_id = format!("task_auto_{}", Uuid::new_v4().simple());
    let workflow_id = auto_workflow_id_for_task(&task_id);
    let plan_revision = format!("auto_plan_{}", Uuid::new_v4().simple());
    let baseline_commit = format!("auto_base_{}", Uuid::new_v4().simple());
    let machine = registry
        .activate(&workflow_id, &plan_revision, &baseline_commit, 1)
        .map_err(machine_error_to_api)?;
    machine
        .prepare_auto_implement()
        .map_err(machine_error_to_api)?;
    let lease_request = implement_lease_request(&machine.snapshot(), &task_id)
        .map_err(|err| ApiError::internal(format!("automatic workflow lease failed: {err}")))?;
    let token = mint_lease(&state.signing_key, lease_request, Duration::from_secs(300));
    let verified = state
        .lease_verifier
        .verify(&token, &request.intent, unix_now())
        .map_err(|_| ApiError::internal("automatic workflow lease verification failed"))?;
    request.workflow_task_id = Some(task_id);
    Ok((verified, machine))
}

/// S6 enforce accept-boundary (review R1-f1/f2): bind a verified implement/review lease to the
/// actual task and advance the workflow BEFORE the task is created/spawned, so (a) the returned
/// registry task is provably the lease's `task_id`, and (b) a second lease for the same
/// stage/attempt cannot also be accepted (the machine has left `StageReady`). Returns the id the
/// session MUST be created with (`Some`) for implement/review/overview. Overview (Phase 0c item 3)
/// is now task-bound too: its lease task_id must match the submission and is durably reserved
/// (single-use overview run), though no machine phase advances here (overview has no running
/// phase); its gate verdict is recorded later via the driver, itself bound to that terminal-Done
/// task. Called after `verify` already consumed the lease's single-use jti.
fn accept_workflow_transition(
    machine: &Arc<WorkflowMachine>,
    verified: &VerifiedLease,
    request: &SubmitTaskRequest,
) -> Result<Option<String>, ApiError> {
    let claims = &verified.claims;
    match &claims.transition {
        LeaseTransition::PlanReview { task_id } => {
            if request.workflow_task_id.as_deref() != Some(task_id.as_str()) {
                return Err(ApiError::forbidden(
                    "submission workflow_task_id does not match the plan-review lease task id",
                ));
            }
            validate_workflow_task_id(task_id)?;
            machine
                .begin_bound_plan_review(
                    task_id,
                    &claims.workflow_id,
                    claims.approval_epoch,
                    &claims.plan_revision,
                    &claims.baseline_commit,
                )
                .map_err(machine_error_to_api)?;
            if let Err(err) = reserve_or_conflict(machine, task_id) {
                let _ = machine.rollback_unspawned_accept(
                    task_id,
                    "workflow task id reservation failed after plan-review begin",
                );
                return Err(err);
            }
            Ok(Some(task_id.clone()))
        }
        LeaseTransition::Implement {
            stage_id,
            task_id,
            expected_parent,
            ..
        } => {
            if request.workflow_task_id.as_deref() != Some(task_id.as_str()) {
                return Err(ApiError::forbidden(
                    "submission workflow_task_id does not match the implement lease task id",
                ));
            }
            validate_workflow_task_id(task_id)?;
            machine
                .begin_bound_stage_impl(
                    *stage_id,
                    task_id,
                    expected_parent,
                    true,
                    &claims.plan_revision,
                    &claims.workflow_id,
                    claims.approval_epoch,
                    &claims.plan_revision,
                    &claims.baseline_commit,
                )
                .map_err(machine_error_to_api)?;
            if let Err(err) = reserve_or_conflict(machine, task_id) {
                let _ = machine.rollback_unspawned_accept(
                    task_id,
                    "workflow task id reservation failed after stage implementation begin",
                );
                return Err(err);
            }
            Ok(Some(task_id.clone()))
        }
        LeaseTransition::Review {
            stage_id,
            impl_task_id,
            result_commit,
            task_id,
        } => {
            let Some(review_task_id) = request.workflow_task_id.as_deref() else {
                return Err(ApiError::forbidden(
                    "review submission requires a workflow_task_id",
                ));
            };
            if review_task_id != task_id {
                return Err(ApiError::forbidden(
                    "submission workflow_task_id does not match the review lease task id",
                ));
            }
            validate_workflow_task_id(review_task_id)?;
            machine
                .begin_bound_stage_review(
                    *stage_id,
                    impl_task_id,
                    result_commit,
                    // Cooperative claim under D8: the daemon CANNOT observe the caller's worktree, so
                    // the lease-bound `result_commit` is reflected as the `observed_head` and
                    // `tree_clean = true` is ASSUMED. This is NOT independent / daemon-observed
                    // verification of the caller's git state — the lease HMAC raises the bar on the
                    // claim and every transition is audited, but acceptance here is cooperative (D8).
                    result_commit,
                    true,
                    &claims.plan_revision,
                    review_task_id,
                    &claims.workflow_id,
                    claims.approval_epoch,
                    &claims.plan_revision,
                    &claims.baseline_commit,
                )
                .map_err(machine_error_to_api)?;
            if let Err(err) = reserve_or_conflict(machine, review_task_id) {
                let _ = machine.rollback_unspawned_accept(
                    review_task_id,
                    "workflow task id reservation failed after stage review begin",
                );
                return Err(err);
            }
            Ok(Some(review_task_id.to_string()))
        }
        // Item 3 (LIGHT design, no new persisted Phase): bind the overview run to its lease
        // task_id and durably reserve it, mirroring PlanReview/Review, so an overview is a
        // tracked single-use task. WITHOUT adding an `OverviewRunning` Phase variant (no
        // SCHEMA_VERSION bump), `begin_overview` records the accepted run in the additive
        // `pending_overview` marker (single-active: a second concurrent overview is rejected),
        // and the later gate verdict (recorded via the driver) is bound to THIS task through that
        // marker. The arm below reserves the task id BEFORE calling `begin_overview`, so the
        // `pending_overview` marker is published only after reservation succeeds (round-2 race fix).
        LeaseTransition::Overview { phase, task_id, .. } => {
            if request.workflow_task_id.as_deref() != Some(task_id.as_str()) {
                return Err(ApiError::forbidden(
                    "submission workflow_task_id does not match the overview lease task id",
                ));
            }
            validate_workflow_task_id(task_id)?;
            // Phase 0c round-2 (FIX-FIRST): reserve the overview task id BEFORE publishing the
            // `pending_overview` marker. A bound overview verdict (`record_*_overview_for_task`)
            // can only advance the gate once the marker is set, and the marker is now set ONLY
            // after reservation succeeds — so a stale, already-reserved same-id Done task fails
            // reservation here (409) and no marker is ever observable. This closes the prior
            // begin->reserve race where the marker was briefly visible before reservation, letting
            // a concurrent verdict reusing that id slip through. (If `begin_overview` then fails
            // single-active, the reservation is orphaned — tolerable: ids are single-use.)
            reserve_or_conflict(machine, task_id)?;
            machine
                .begin_overview(
                    *phase,
                    task_id,
                    &claims.workflow_id,
                    claims.approval_epoch,
                    &claims.plan_revision,
                    &claims.baseline_commit,
                )
                .map_err(machine_error_to_api)?;
            Ok(Some(task_id.clone()))
        }
    }
}

fn reserve_or_conflict(machine: &Arc<WorkflowMachine>, task_id: &str) -> Result<(), ApiError> {
    match machine.reserve_task_id(task_id) {
        Ok(true) => Ok(()),
        Ok(false) => Err(ApiError::conflict("workflow task id is already reserved")),
        Err(_) => Err(ApiError::internal("workflow store error")),
    }
}

#[derive(Debug, Serialize)]
pub struct WorkflowStatusResponse {
    pub record: WorkflowRecord,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub degraded_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct WorkflowStatusQuery {
    #[serde(default)]
    workflow_id: Option<String>,
}

async fn workflow_status(
    State(state): State<AppState>,
    Query(query): Query<WorkflowStatusQuery>,
) -> Result<Json<WorkflowStatusResponse>, ApiError> {
    let registry = state
        .workflow_registry
        .as_ref()
        .ok_or_else(|| ApiError::service_unavailable("workflow enforcement is not active"))?;
    let record = match query.workflow_id {
        Some(id) => registry
            .snapshot_of(&id)
            .map_err(machine_error_to_api)?
            .ok_or_else(|| ApiError::not_found("unknown workflow"))?,
        // No id: return the sole workflow if exactly one exists; otherwise the caller must
        // disambiguate (multiple concurrent workflows are now allowed).
        None => {
            let ids = registry
                .store()
                .list_workflow_ids()
                .map_err(|_| ApiError::internal("workflow store error"))?;
            match ids.as_slice() {
                [only] => registry
                    .snapshot_of(only)
                    .map_err(machine_error_to_api)?
                    .ok_or_else(|| ApiError::internal("workflow store error"))?,
                [] => return Err(ApiError::not_found("no active workflow")),
                _ => return Err(ApiError::bad_request("specify workflow_id")),
            }
        }
    };
    let degraded_reason = workflow_degraded_reason(&state, &record);
    Ok(Json(WorkflowStatusResponse {
        record,
        degraded_reason,
    }))
}

#[derive(Debug, Serialize)]
pub struct WorkflowListResponse {
    pub workflows: Vec<WorkflowRecord>,
}

/// Operator-only listing of every active workflow (same auth as status). Each workflow is
/// keyed by `workflow_id`; concurrent workflows are independent.
async fn workflow_list(
    State(state): State<AppState>,
) -> Result<Json<WorkflowListResponse>, ApiError> {
    let registry = state
        .workflow_registry
        .as_ref()
        .ok_or_else(|| ApiError::service_unavailable("workflow enforcement is not active"))?;
    let workflows = registry.list().map_err(machine_error_to_api)?;
    Ok(Json(WorkflowListResponse { workflows }))
}

/// A single workflow transition. Each variant maps 1:1 to a `WorkflowMachine` method; the
/// machine itself enforces phase/stage/plan-revision invariants and fails closed, so this
/// handler is a thin, authenticated shell that never relaxes a transition rule.
#[derive(Debug, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum WorkflowCommand {
    // NOTE: `Activate` carries no `workflow_id` field of its own. The target id comes from
    // the top-level `AdvanceRequest.workflow_id`, both to route uniformly AND to avoid a
    // `#[serde(flatten)]` key collision (a flattened enum variant cannot share a key name
    // with an outer struct field). The wire format is unchanged: `workflow_id` still sits at
    // the top level of the JSON body.
    Activate {
        plan_revision: String,
        baseline: String,
        stages: u32,
    },
    PlanReview {
        #[serde(default)]
        task_id: Option<String>,
        verdict: Verdict,
        source: String,
    },
    PreexecOverview {
        // Phase 0c item 3: an overview verdict is bound to a terminal-Done overview task (the
        // single-use task the accept boundary reserved). Optional on the wire, required by the
        // handler — same pattern as PlanReview/RecordStageReview.
        #[serde(default)]
        task_id: Option<String>,
        verdict: Verdict,
        source: String,
    },
    HumanApproval {
        source: String,
    },
    BeginStageImpl {
        stage_id: u32,
        impl_task_id: String,
        head: String,
        tree_clean: bool,
        observed_plan_revision: String,
    },
    BeginStageReview {
        stage_id: u32,
        impl_task_id: String,
        result_commit: String,
        observed_head: String,
        tree_clean: bool,
        observed_plan_revision: String,
        review_task_id: String,
    },
    RecordStageReview {
        #[serde(default)]
        task_id: Option<String>,
        verdict: Verdict,
    },
    PostexecOverview {
        // Phase 0c item 3: bound to a terminal-Done overview task (see PreexecOverview).
        #[serde(default)]
        task_id: Option<String>,
        verdict: Verdict,
        observed_plan_revision: String,
        source: String,
    },
    AbandonInFlight {
        reason: String,
    },
    /// Phase 0c item 5: operator escape from a STUCK non-terminal phase. Resets ANY non-`Done`
    /// phase (including the idle ones `AbandonInFlight` refuses) to a fresh `Draft` with an audited
    /// `reason`. `Done` is excluded — use `Activate` to start fresh from a completed workflow.
    ForceResetToDraft {
        reason: String,
    },
    BeginRemediation {
        new_plan_revision: String,
        new_baseline_commit: String,
    },
}

/// The operator `advance` body: an optional `workflow_id` (which workflow the command
/// targets) plus the flattened `WorkflowCommand`. For `Activate` the `workflow_id` is the
/// (possibly new) id to activate; for every other command it selects an EXISTING workflow
/// (or defaults to the sole one when exactly one exists).
#[derive(Debug, Deserialize)]
pub struct AdvanceRequest {
    #[serde(default)]
    workflow_id: Option<String>,
    #[serde(flatten)]
    command: WorkflowCommand,
}

/// Resolve the EXISTING workflow a non-activate command targets: the given `workflow_id`, or
/// the sole workflow when exactly one exists. Fails closed for an unknown/ambiguous id.
fn resolve_advance_target(
    registry: &Arc<WorkflowRegistry>,
    workflow_id: Option<&str>,
) -> Result<Arc<WorkflowMachine>, ApiError> {
    let wid = match workflow_id {
        Some(id) => id.to_string(),
        None => {
            let ids = registry
                .store()
                .list_workflow_ids()
                .map_err(|_| ApiError::internal("workflow store error"))?;
            match ids.as_slice() {
                [only] => only.clone(),
                [] => return Err(ApiError::bad_request("no active workflow")),
                _ => return Err(ApiError::bad_request("specify workflow_id")),
            }
        }
    };
    registry
        .get_existing(&wid)
        .map_err(|_| ApiError::internal("workflow store error"))?
        .ok_or_else(|| ApiError::bad_request("unknown workflow"))
}

async fn advance_workflow(
    State(state): State<AppState>,
    Json(req): Json<AdvanceRequest>,
) -> Result<Json<WorkflowStatusResponse>, ApiError> {
    let registry = state
        .workflow_registry
        .as_ref()
        .ok_or_else(|| ApiError::service_unavailable("workflow enforcement is not active"))?;
    let AdvanceRequest {
        workflow_id,
        command,
    } = req;

    // Resolve the target machine. `Activate` creates/re-activates its OWN id (and applies the
    // transition during resolution); every other command targets an EXISTING workflow.
    let machine = match &command {
        WorkflowCommand::Activate {
            plan_revision,
            baseline,
            stages,
        } => {
            if *stages == 0 {
                return Err(ApiError::bad_request("stages must be >= 1"));
            }
            let Some(activate_id) = workflow_id.as_deref() else {
                return Err(ApiError::bad_request("activate requires workflow_id"));
            };
            // CONCURRENCY CHANGE: activating a NEW workflow_id is intentionally NOT blocked
            // by another workflow's in-flight task. Concurrent per-id workflows are allowed,
            // so the old global cross-workflow "any queued/running task" block was removed.
            // Re-activating an existing id is still guarded by the per-id machine's
            // `Draft|Done` rule (a mid-flight workflow is never clobbered).
            registry
                .activate(activate_id, plan_revision, baseline, *stages)
                .map_err(machine_error_to_api)?
        }
        _ => resolve_advance_target(registry, workflow_id.as_deref())?,
    };

    match command {
        // Activation already applied during resolution above.
        WorkflowCommand::Activate { .. } => {}
        WorkflowCommand::PlanReview {
            task_id,
            verdict,
            source,
        } => {
            // Item 1: the operator verdict path is now task-bound ONLY (terminal-Done evidence).
            // The taskless fallback is gone — a wedged workflow is reset via abandon/force-reset.
            let Some(task_id) = task_id.as_deref() else {
                return Err(ApiError::bad_request(WORKFLOW_VERDICT_REQUIRES_TASK_ID));
            };
            // CHEAP (a): reject a malformed task_id as a 400 before any registry/machine lookup.
            validate_workflow_task_id(task_id)?;
            require_terminal_done_task(&state, task_id)?;
            machine
                .record_plan_review_for_task(task_id, verdict, &source)
                .map_err(machine_error_to_api)?;
        }
        WorkflowCommand::PreexecOverview {
            task_id,
            verdict,
            source,
        } => {
            // Item 3 (FIX-FIRST): the verdict is bound to the SAME overview task the accept
            // boundary reserved — `record_preexec_overview_for_task` requires `pending_overview`
            // to name this task, so an unrelated Done task cannot advance the gate. The task must
            // also be terminal-Done evidence.
            let Some(task_id) = task_id.as_deref() else {
                return Err(ApiError::bad_request(WORKFLOW_VERDICT_REQUIRES_TASK_ID));
            };
            validate_workflow_task_id(task_id)?;
            require_terminal_done_task(&state, task_id)?;
            machine
                .record_preexec_overview_for_task(task_id, verdict, &source)
                .map_err(machine_error_to_api)?;
        }
        WorkflowCommand::HumanApproval { source } => {
            machine
                .record_human_approval(&source)
                .map_err(machine_error_to_api)?;
        }
        WorkflowCommand::BeginStageImpl {
            stage_id,
            impl_task_id,
            head,
            tree_clean,
            observed_plan_revision,
        } => {
            // Item 2: this operator-driver path drives the NON-bound machine method. Validate the
            // task id (the bound accept boundary already does) so a malformed id is a 400 here, and
            // the machine tags the audit log with an "operator-driver" source marker.
            validate_workflow_task_id(&impl_task_id)?;
            machine
                .begin_stage_impl(
                    stage_id,
                    &impl_task_id,
                    &head,
                    tree_clean,
                    &observed_plan_revision,
                )
                .map_err(machine_error_to_api)?;
        }
        WorkflowCommand::BeginStageReview {
            stage_id,
            impl_task_id,
            result_commit,
            observed_head,
            tree_clean,
            observed_plan_revision,
            review_task_id,
        } => {
            // Item 2: validate both bound ids on the operator-driver path before the machine call.
            validate_workflow_task_id(&impl_task_id)?;
            validate_workflow_task_id(&review_task_id)?;
            machine
                .begin_stage_review(
                    stage_id,
                    &impl_task_id,
                    &result_commit,
                    &observed_head,
                    tree_clean,
                    &observed_plan_revision,
                    &review_task_id,
                )
                .map_err(machine_error_to_api)?;
        }
        WorkflowCommand::RecordStageReview { task_id, verdict } => {
            // Item 1: task-bound ONLY — the taskless fallback is gone.
            let Some(task_id) = task_id.as_deref() else {
                return Err(ApiError::bad_request(WORKFLOW_VERDICT_REQUIRES_TASK_ID));
            };
            // CHEAP (a): reject a malformed task_id as a 400 before any registry/machine lookup.
            validate_workflow_task_id(task_id)?;
            require_terminal_done_task(&state, task_id)?;
            machine
                .record_stage_review_for_task(task_id, verdict)
                .map_err(machine_error_to_api)?;
        }
        WorkflowCommand::PostexecOverview {
            task_id,
            verdict,
            observed_plan_revision,
            source,
        } => {
            // Item 3 (FIX-FIRST): bind the post-exec overview verdict to the SAME overview task the
            // accept boundary reserved (via `pending_overview`), and require terminal-Done evidence.
            let Some(task_id) = task_id.as_deref() else {
                return Err(ApiError::bad_request(WORKFLOW_VERDICT_REQUIRES_TASK_ID));
            };
            validate_workflow_task_id(task_id)?;
            require_terminal_done_task(&state, task_id)?;
            machine
                .record_postexec_overview_for_task(
                    task_id,
                    verdict,
                    &observed_plan_revision,
                    &source,
                )
                .map_err(machine_error_to_api)?;
        }
        WorkflowCommand::AbandonInFlight { reason } => {
            machine
                .abandon_in_flight(&reason)
                .map_err(machine_error_to_api)?;
        }
        WorkflowCommand::ForceResetToDraft { reason } => {
            // Item 5: operator escape from a stuck non-terminal phase → Draft (audited reason).
            machine
                .force_reset_to_draft(&reason)
                .map_err(machine_error_to_api)?;
        }
        WorkflowCommand::BeginRemediation {
            new_plan_revision,
            new_baseline_commit,
        } => {
            machine
                .begin_remediation(&new_plan_revision, &new_baseline_commit)
                .map_err(machine_error_to_api)?;
        }
    }
    Ok(Json(WorkflowStatusResponse {
        record: machine.snapshot(),
        degraded_reason: None,
    }))
}

/// Build the operator-status `degraded_reason` for an in-flight workflow task.
///
/// Phase 0e (item 3 — leak redaction): the reason is REDACTED to a non-sensitive summary. It names
/// only the bounded phase category (`plan_review` / `stage_impl` / `stage_review`) and, for a
/// terminal-error task, the task's short, stable `error_kind` classifier (length-bounded). It MUST
/// NOT embed the raw in-flight `task_id` or the registry `error_message` — both are free-form
/// (provider/path text) and would leak filesystem paths or raw provider error text into this
/// operator-facing field. The structured `WorkflowRecord.phase` (returned alongside in the same
/// response) still carries the task_id for an operator who needs to correlate, so no diagnostic
/// capability is lost — only the free-form leak is removed.
fn workflow_degraded_reason(state: &AppState, record: &WorkflowRecord) -> Option<String> {
    let (kind, task_id) = match &record.phase {
        crate::workflow::Phase::PlanReviewRunning { task_id, .. } => ("plan_review", task_id),
        crate::workflow::Phase::StageImplRunning { task_id, .. } => ("stage_impl", task_id),
        crate::workflow::Phase::StageReviewRunning { task_id, .. } => ("stage_review", task_id),
        _ => return None,
    };
    match state.registry.get(task_id) {
        Ok(task) if task.state == SessionState::Error => Some(format!(
            "{kind} task is in terminal error{}",
            redacted_error_kind(task.error_kind.as_deref())
        )),
        Ok(_) => None,
        Err(_) => Some(format!("{kind} task is missing from registry")),
    }
}

/// Bound the short, stable `error_kind` classifier for the operator degraded reason. The registry
/// already treats `error_kind` as safe to surface (unlike the free-form `error_message`, which it
/// never surfaces — see `registry.rs`); this additionally length-bounds it on a char boundary so a
/// malformed/oversized classifier cannot bloat the operator status payload. Returns an empty string
/// when there is no usable classifier.
fn redacted_error_kind(kind: Option<&str>) -> String {
    const MAX_KIND_BYTES: usize = 64;
    match kind.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => {
            let mut bounded = value.to_string();
            if bounded.len() > MAX_KIND_BYTES {
                let mut end = MAX_KIND_BYTES;
                while end > 0 && !bounded.is_char_boundary(end) {
                    end -= 1;
                }
                bounded.truncate(end);
            }
            format!(" (kind={bounded})")
        }
        None => String::new(),
    }
}

/// Phase 1 / Pro #4 — pure decision for workflow auto-reconcile. `kind` is the in-flight phase
/// category; `task_state` is the registry state of its task (`None` = the row is missing). A
/// terminal-error or missing task means the workflow can never receive a verdict, so it is WEDGED and
/// must be auto-abandoned (returns the audited reason). A still-running task (Queued/Running) or a
/// terminal-success task whose verdict is merely pending (Done/Confirmed/Reaped plus a successful
/// immutable outcome) is LEFT alone (None).
fn decide_workflow_reconcile(
    kind: &str,
    task_state: Option<SessionState>,
    task_outcome: Option<TaskOutcome>,
) -> Option<String> {
    match (task_state, task_outcome) {
        (Some(SessionState::Confirmed | SessionState::Reaped), Some(TaskOutcome::Error)) => Some(
            format!("auto-reconcile: in-flight {kind} task has a confirmed terminal error"),
        ),
        (Some(SessionState::Confirmed | SessionState::Reaped), Some(TaskOutcome::Cancelled)) => {
            Some(format!(
                "auto-reconcile: in-flight {kind} task has a confirmed cancellation"
            ))
        }
        (Some(SessionState::Confirmed | SessionState::Reaped), None) => Some(format!(
            "auto-reconcile: in-flight {kind} task has no valid terminal outcome"
        )),
        (None, _) => Some(format!(
            "auto-reconcile: in-flight {kind} task missing from registry"
        )),
        (Some(SessionState::Error), _) => Some(format!(
            "auto-reconcile: in-flight {kind} task is in terminal error"
        )),
        (Some(SessionState::Cancelled), _) => Some(format!(
            "auto-reconcile: in-flight {kind} task was cancelled"
        )),
        // Explicit (NO wildcard) so a future SessionState variant (e.g. Cancelled/TimedOut) forces a
        // compile error here + a deliberate abandon/leave decision, instead of silently leaving a
        // wedged workflow. Queued/Running = still working; Done/Confirmed/Reaped with Success =
        // terminal-success with the verdict merely pending (the verdict path records it) — leave alone.
        (Some(SessionState::Queued), _)
        | (Some(SessionState::Running), _)
        | (Some(SessionState::Deferred), _)
        | (Some(SessionState::Cancelling), _)
        | (Some(SessionState::Done), Some(TaskOutcome::Success))
        | (Some(SessionState::Confirmed), Some(TaskOutcome::Success))
        | (Some(SessionState::Reaped), Some(TaskOutcome::Success)) => None,
        (Some(SessionState::Done), _) => Some(format!(
            "auto-reconcile: in-flight {kind} task has an invalid Done outcome"
        )),
    }
}

/// Item 1/3: the operator verdict path (plan-review / stage-review / overview) is task-bound only.
/// A verdict with no `task_id` is rejected with this message rather than silently advancing on no
/// terminal-Done evidence; a genuinely wedged workflow is reset via abandon/force-reset instead.
const WORKFLOW_VERDICT_REQUIRES_TASK_ID: &str =
    "plan-review/stage-review/overview verdict requires task_id (terminal-Done evidence); use abandon_in_flight or force_reset_to_draft to reset a wedged workflow";

fn require_terminal_done_task(state: &AppState, task_id: &str) -> Result<(), ApiError> {
    let record = state.registry.get(task_id).map_err(ApiError::from)?;
    if record.state == SessionState::Done {
        Ok(())
    } else {
        Err(ApiError::conflict(
            "workflow verdict task must exist and be terminal done",
        ))
    }
}

#[derive(Debug, Serialize)]
pub struct CancelAck {
    pub task_id: String,
    pub state: SessionState,
    pub terminal: bool,
}

async fn cancel_task(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<CancelAck>, ApiError> {
    let r = state.registry.request_cancel(&id)?;
    if !r.state.is_terminal() {
        state.cancellations.token_for(&id).cancel();
    }
    let r = state.registry.get(&id)?;
    Ok(Json(CancelAck {
        task_id: r.id,
        state: r.state,
        terminal: r.state.is_terminal(),
    }))
}

async fn reload_config(State(state): State<AppState>) -> Result<Json<serde_json::Value>, ApiError> {
    state.providers.reload_nvidia_models()?;
    let disk_config = AppConfig::load_from_env()
        .map_err(|error| ApiError::internal(format!("reload config failed: {error}")))?;
    let previous_web_capacity = state.scheduler.web_capacity();
    let requested_web_capacity = disk_config.limits.active_web.max(1);
    let active_web = state
        .scheduler
        .increase_web_capacity(requested_web_capacity);
    Ok(Json(json!({
        "ok": true,
        "reloaded": ["nvidia_models", "increased_web_capacity"],
        "previous_active_web": previous_web_capacity,
        "requested_active_web": requested_web_capacity,
        "active_web": active_web,
        "restart_required_for_decrease": requested_web_capacity < previous_web_capacity
    })))
}

fn update_maintenance_snapshot(
    snapshot: &Arc<Mutex<MaintenanceSnapshot>>,
    update: impl FnOnce(&mut MaintenanceSnapshot),
) {
    match snapshot.lock() {
        Ok(mut guard) => update(&mut guard),
        Err(poisoned) => {
            warn!("maintenance status mutex was poisoned; recovering inner snapshot");
            let mut guard = poisoned.into_inner();
            update(&mut guard);
        }
    }
}

fn read_maintenance_snapshot(snapshot: &Arc<Mutex<MaintenanceSnapshot>>) -> MaintenanceSnapshot {
    match snapshot.lock() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => {
            warn!("maintenance status mutex was poisoned; recovering inner snapshot");
            poisoned.into_inner().clone()
        }
    }
}

fn update_dispatch_snapshot(
    snapshot: &Arc<Mutex<DispatchSnapshot>>,
    update: impl FnOnce(&mut DispatchSnapshot),
) {
    match snapshot.lock() {
        Ok(mut guard) => update(&mut guard),
        Err(poisoned) => {
            warn!("dispatch status mutex was poisoned; recovering inner snapshot");
            let mut guard = poisoned.into_inner();
            update(&mut guard);
        }
    }
}

fn read_dispatch_snapshot(snapshot: &Arc<Mutex<DispatchSnapshot>>) -> DispatchSnapshot {
    match snapshot.lock() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => {
            warn!("dispatch status mutex was poisoned; recovering inner snapshot");
            poisoned.into_inner().clone()
        }
    }
}

fn rfc3339(time: SystemTime) -> String {
    DateTime::<Utc>::from(time).to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Unix seconds for capability/lease verification clocks.
fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Initial stateless capability window: covers provider attempts, retry delays, one pacing interval,
/// follow-up grace, and cleanup slack. Queue residence itself is unbounded; after this window the
/// middleware accepts only a MAC-valid, correctly task-bound token whose persisted task is still
/// active or inside its configured terminal retention period.
const CAPABILITY_TTL_GRACE_SECONDS: u64 = 300;
fn capability_ttl(config: &AppConfig, provider: ProviderKind, persistent: bool) -> Duration {
    if let Some(ttl_seconds) = config.server.task_capability_ttl_seconds {
        return Duration::from_secs(ttl_seconds);
    }

    let provider_lifecycle = match provider {
        ProviderKind::Chatgpt => {
            let attempts = u64::from(config.providers.chatgpt_runner_max_model_retries.max(1));
            provider_effective_max_wait_seconds(config, provider)
                .saturating_mul(attempts)
                .saturating_add(
                    config
                        .providers
                        .chatgpt_retry_min_seconds
                        .max(600)
                        .saturating_mul(attempts.saturating_sub(1)),
                )
        }
        ProviderKind::Gemini | ProviderKind::Nvidia => {
            provider_effective_max_wait_seconds(config, provider)
        }
    };
    let followup_grace = if persistent {
        config
            .retention
            .tab_followup_grace_minutes
            .saturating_mul(60)
    } else {
        0
    };
    Duration::from_secs(
        provider_lifecycle
            .saturating_add(config.queue.backlog_spacing_seconds)
            .saturating_add(followup_grace)
            .saturating_add(CAPABILITY_TTL_GRACE_SECONDS),
    )
}

fn provider_effective_max_wait_seconds(config: &AppConfig, provider: ProviderKind) -> u64 {
    match provider {
        ProviderKind::Chatgpt | ProviderKind::Gemini => {
            config.providers.chatgpt_max_wait_minutes.saturating_mul(60)
        }
        ProviderKind::Nvidia => config
            .providers
            .nvidia_request_timeout_seconds
            .max(config.providers.nvidia_retry_max_seconds),
    }
}

/// Keep the error channel finite without altering the success product (`result_text`).
const MAX_ERROR_BYTES: usize = 4096;
fn bound_error_message(message: Option<String>) -> Option<String> {
    message.map(|mut m| {
        if m.len() > MAX_ERROR_BYTES {
            let mut end = MAX_ERROR_BYTES;
            while end > 0 && !m.is_char_boundary(end) {
                end -= 1;
            }
            m.truncate(end);
        }
        m
    })
}

fn default_one_shot_request() -> bool {
    true
}

fn tab_deadline_from_now(config: &AppConfig, session: &SessionRecord) -> String {
    compute_tab_deadline_rfc3339(
        SystemTime::now(),
        session.one_shot,
        session.expects_followup,
        Duration::from_secs(config.retention.tab_reclaim_minutes.saturating_mul(60)),
        Duration::from_secs(
            config
                .retention
                .tab_followup_grace_minutes
                .saturating_mul(60),
        ),
    )
}

fn parse_optional_provider(value: Option<String>) -> Result<Option<ProviderKind>, ApiError> {
    value
        .map(|provider| provider.parse().map_err(ApiError::bad_request))
        .transpose()
}

fn parse_optional_state(value: Option<String>) -> Result<Option<SessionState>, ApiError> {
    value
        .map(|state| state.parse().map_err(ApiError::bad_request))
        .transpose()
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

const PRO_ACTIVITY_REJECT_RUNNER_KIND: &str = "pro-activity-reject";

fn is_pro_activity_reject(err: &ProviderError) -> bool {
    matches!(
        err,
        ProviderError::RunnerError { kind, .. } if kind == PRO_ACTIVITY_REJECT_RUNNER_KIND
    )
}

#[derive(Debug, Serialize)]
struct ErrorResponse {
    error: String,
}

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: message.into(),
        }
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            message: message.into(),
        }
    }

    fn not_implemented(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_IMPLEMENTED,
            message: message.into(),
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: message.into(),
        }
    }

    fn unauthorized(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            message: message.into(),
        }
    }

    fn forbidden(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            message: message.into(),
        }
    }

    fn service_unavailable(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: message.into(),
        }
    }

    fn conflict(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            message: message.into(),
        }
    }
}

/// Stage M: map a follow-up accept rejection to the right HTTP status. A held lease is a transient
/// conflict (the caller can retry once the current follow-up finishes) → 409; a missing parent → 404;
/// a non-web / non-reusable parent is a client mistake → 400. A non-FollowupRejected RegistryError
/// (e.g. a DB error) falls through to the generic mapping (typically 500/503).
fn map_followup_error(err: RegistryError) -> ApiError {
    match err {
        RegistryError::FollowupRejected(reject) => match reject {
            FollowupReject::ParentNotFound(_) => ApiError::not_found(reject.to_string()),
            // Both are transient "the tab is busy right now, retry once it frees" conditions: a lease
            // is held by another follow-up, or the parent itself has not finished driving the tab yet.
            FollowupReject::LeaseHeld(_, _) | FollowupReject::ParentNotSettled(_, _) => {
                ApiError::conflict(reject.to_string())
            }
            FollowupReject::ParentNotWeb(_)
            | FollowupReject::ParentTabNotReusable(_, _)
            | FollowupReject::ParentIsFollowup(_)
            | FollowupReject::ProviderMismatch(_, _, _) => {
                ApiError::bad_request(reject.to_string())
            }
        },
        other => ApiError::from(other),
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(ErrorResponse {
                error: self.message,
            }),
        )
            .into_response()
    }
}

impl From<RegistryError> for ApiError {
    fn from(err: RegistryError) -> Self {
        match err {
            RegistryError::NotFound(id) => ApiError::not_found(format!("task not found: {id}")),
            RegistryError::InvalidTransition { .. } => ApiError::bad_request(err.to_string()),
            RegistryError::Poisoned => ApiError::service_unavailable(err.to_string()),
            RegistryError::IdempotencyConflict => ApiError::conflict(err.to_string()),
            // A follow-up rejection that reaches the generic mapping (it shouldn't — submit_task uses
            // map_followup_error) is still a client-side condition, not a 500: a held lease is a
            // conflict, everything else is a bad request.
            RegistryError::FollowupRejected(
                FollowupReject::LeaseHeld(_, _) | FollowupReject::ParentNotSettled(_, _),
            ) => ApiError::conflict(err.to_string()),
            RegistryError::FollowupRejected(_) => ApiError::bad_request(err.to_string()),
            other => ApiError::internal(other.to_string()),
        }
    }
}

impl From<ReaperError> for ApiError {
    fn from(err: ReaperError) -> Self {
        match err {
            ReaperError::Registry(RegistryError::NotFound(id)) => {
                ApiError::not_found(format!("task not found: {id}"))
            }
            ReaperError::Registry(RegistryError::InvalidTransition { .. }) => {
                ApiError::bad_request(err.to_string())
            }
            ReaperError::Registry(RegistryError::Poisoned) => {
                ApiError::service_unavailable(err.to_string())
            }
            other => ApiError::internal(other.to_string()),
        }
    }
}

impl From<ProviderError> for ApiError {
    fn from(err: ProviderError) -> Self {
        match err {
            ProviderError::NotImplemented(_) => ApiError::not_implemented(err.to_string()),
            ProviderError::InvalidAttachment { .. } => ApiError::bad_request(err.to_string()),
            ProviderError::ModelConfig(_) => ApiError::internal(err.to_string()),
            ProviderError::RouterStatus { .. } => ApiError::internal(err.to_string()),
            ProviderError::Http(_) => ApiError::internal(err.to_string()),
            ProviderError::MissingText => ApiError::internal(err.to_string()),
            ProviderError::Agent(_) => ApiError::internal(err.to_string()),
            ProviderError::RunnerLaunch { .. } => ApiError::internal(err.to_string()),
            ProviderError::RunnerLaunchTimeout { .. } => ApiError::internal(err.to_string()),
            ProviderError::RunnerError { .. } => ApiError::internal(err.to_string()),
            ProviderError::Deferred { .. } => ApiError::internal(err.to_string()),
            ProviderError::RunnerTimeout { .. } => ApiError::internal(err.to_string()),
            ProviderError::Io(_) => ApiError::internal(err.to_string()),
            ProviderError::Toml(_) => ApiError::internal(err.to_string()),
            ProviderError::Json(_) => ApiError::internal(err.to_string()),
        }
    }
}

impl From<DispatchError> for ApiError {
    fn from(err: DispatchError) -> Self {
        match err {
            DispatchError::NotFound(id) => ApiError::not_found(id),
            DispatchError::BadRequest(message) => ApiError::bad_request(message),
            DispatchError::NotImplemented(message) => ApiError::not_implemented(message),
            other => ApiError::internal(other.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lease::{LeaseRequest, LeaseTransition};
    use std::fs;
    use std::net::SocketAddr;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn submit_task_request_defaults_missing_intent_to_implement() {
        let request: SubmitTaskRequest = serde_json::from_value(json!({
            "provider": "chatgpt",
            "prompt": "change code"
        }))
        .expect("deserialize submit task request without intent");

        assert_eq!(request.intent, None);
        let provider_request = ProviderRunRequest {
            prompt: request.prompt,
            model: request.model,
            attachments: request.attachments,
            intent: request.intent,
            chatgpt_project: None,
            required_app: None,
            expected_result: crate::session::ExpectedResultContract::for_submission(
                request.provider,
                None,
            ),
            temporary: request.one_shot && !request.expects_followup,
        };
        assert_eq!(provider_request.intent_or_implement(), "implement");
    }

    #[test]
    fn required_app_is_generic_xhigh_only_and_canonicalized() {
        let mut accepted: SubmitTaskRequest = serde_json::from_value(json!({
            "provider": "chatgpt",
            "model": "chatgpt-thinking-max",
            "prompt": "Inspect the fixture.",
            "required_app": " Example App "
        }))
        .expect("deserialize required App request");
        validate_required_app(&mut accepted).expect("accept valid App XHigh request");
        assert_eq!(accepted.required_app.as_deref(), Some("Example App"));

        let mut wrong_model: SubmitTaskRequest = serde_json::from_value(json!({
            "provider": "chatgpt",
            "model": "chatgpt-pro",
            "prompt": "Inspect the fixture.",
            "required_app": "Example App"
        }))
        .unwrap();
        assert!(validate_required_app(&mut wrong_model).is_err());

        let mut invalid_app: SubmitTaskRequest = serde_json::from_value(json!({
            "provider": "chatgpt",
            "model": "chatgpt-thinking-max",
            "prompt": "Inspect the fixture.",
            "required_app": "Bad\nApp"
        }))
        .unwrap();
        assert!(validate_required_app(&mut invalid_app).is_err());

        let mut wrong_provider: SubmitTaskRequest = serde_json::from_value(json!({
            "provider": "gemini",
            "model": "chatgpt-thinking-max",
            "prompt": "Inspect the fixture.",
            "required_app": "Example App"
        }))
        .unwrap();
        assert!(validate_required_app(&mut wrong_provider).is_err());
    }

    #[test]
    fn xhigh_model_binding_accepts_unverified_activity_but_rejects_fallback_or_mismatch() {
        let exact: RunnerStatus = serde_json::from_value(json!({
            "status": "done",
            "requested_model_profile": "chatgpt-thinking-max",
            "effective_model_profile": "chatgpt-thinking-max",
            "model_fallback": false,
            "activity_verified": true,
            "provenance": "xhigh_verified"
        }))
        .expect("deserialize exact XHigh status");
        let binding = exact_task_model_binding(&exact).expect("accept exact XHigh status");
        assert!(binding.activity_verified);
        assert_eq!(binding.provenance, "xhigh_verified");

        let unverified: RunnerStatus = serde_json::from_value(json!({
            "status": "done",
            "requested_model_profile": "chatgpt-thinking-max",
            "effective_model_profile": "chatgpt-thinking-max",
            "model_fallback": false,
            "activity_verified": false,
            "provenance": "unverified"
        }))
        .expect("deserialize unverified XHigh status");
        let binding = exact_task_model_binding(&unverified)
            .expect("missing Activity UI is provenance, not a fallback signal");
        assert!(!binding.activity_verified);
        assert_eq!(binding.provenance, "unverified");

        for invalid in [
            json!({
                "status": "done",
                "requested_model_profile": "chatgpt-thinking-max",
                "effective_model_profile": "chatgpt-thinking-max",
                "model_fallback": true,
                "model_fallback_reason": "model-unavailable",
                "activity_verified": true,
                "provenance": "xhigh_verified"
            }),
            json!({
                "status": "done",
                "requested_model_profile": "chatgpt-thinking-max",
                "effective_model_profile": "chatgpt-pro",
                "model_fallback": false,
                "activity_verified": true,
                "provenance": "xhigh_verified"
            }),
            json!({
                "status": "done",
                "requested_model_profile": "chatgpt-thinking-max",
                "effective_model_profile": "chatgpt-thinking-max",
                "model_fallback": false,
                "activity_verified": false,
                "provenance": "mismatch"
            }),
            json!({
                "status": "done",
                "requested_model_profile": "chatgpt-thinking-max",
                "effective_model_profile": "chatgpt-thinking-max",
                "model_fallback": false,
                "activity_verified": true,
                "provenance": "model_claimed"
            }),
        ] {
            let status: RunnerStatus = serde_json::from_value(invalid).expect("invalid status");
            assert!(exact_task_model_binding(&status).is_none());
        }
    }

    #[test]
    fn capability_ttl_covers_all_attempts_queue_followup_and_override() {
        let mut config = AppConfig::default();
        config.providers.chatgpt_max_wait_minutes = 2;
        config.providers.nvidia_retry_max_seconds = 900;
        config.providers.nvidia_request_timeout_seconds = 120;
        config.retention.tab_followup_grace_minutes = 5;

        assert_eq!(
            capability_ttl(&config, ProviderKind::Chatgpt, false),
            Duration::from_secs(2_160)
        );
        assert_eq!(
            capability_ttl(&config, ProviderKind::Chatgpt, true),
            Duration::from_secs(2_460)
        );
        assert_eq!(
            capability_ttl(&config, ProviderKind::Gemini, false),
            Duration::from_secs(720)
        );
        assert_eq!(
            capability_ttl(&config, ProviderKind::Nvidia, false),
            Duration::from_secs(1_500)
        );

        config.server.task_capability_ttl_seconds = Some(42);
        assert_eq!(
            capability_ttl(&config, ProviderKind::Nvidia, true),
            Duration::from_secs(42)
        );
    }

    #[test]
    fn default_chatgpt_capability_survives_attempt_three_and_followup_grace() {
        let config = AppConfig::default();
        assert_eq!(
            capability_ttl(&config, ProviderKind::Chatgpt, false),
            Duration::from_secs(29_700)
        );
        assert_eq!(
            capability_ttl(&config, ProviderKind::Chatgpt, true),
            Duration::from_secs(40_500)
        );
    }

    #[tokio::test]
    async fn confirm_done_reports_reaped_even_without_archived_artifacts() {
        let state = AppState::bootstrap(test_config_with_token(None)).unwrap();
        let session = state
            .registry
            .create_session(NewSession {
                provider: ProviderKind::Nvidia,
                model_alias: None,
                prompt: "no artifacts".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        state.registry.mark_running(&session.id).unwrap();
        state
            .registry
            .mark_done(&session.id, None, "done".to_string(), None)
            .unwrap();

        let Json(ack) = confirm_done(State(state), Path(session.id.clone()))
            .await
            .unwrap();

        assert_eq!(ack.task_id, session.id);
        assert_eq!(ack.state, SessionState::Reaped);
        assert!(ack.reaped);
    }

    #[test]
    fn expired_capability_tracks_unbounded_queue_and_bounded_retention_lifecycle() {
        let mut config = test_config_with_token(None);
        config.retention.finished_ttl_hours = 1;
        let state = AppState::bootstrap(config).unwrap();
        let session = state
            .registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: None,
                prompt: "queued for an unbounded interval".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        let issued_at = unix_now();
        let capability =
            TaskCapability::mint(&state.signing_key, &session.id, Duration::from_secs(1));
        let expired_now = issued_at.saturating_add(60);

        assert!(task_capability_authorizes(
            &state,
            &capability,
            &session.id,
            expired_now,
        ));
        state.registry.mark_running(&session.id).unwrap();
        state
            .registry
            .mark_done(&session.id, None, "done".to_string(), None)
            .unwrap();
        assert!(task_capability_authorizes(
            &state,
            &capability,
            &session.id,
            expired_now,
        ));
        assert!(!task_capability_authorizes(
            &state,
            &capability,
            &session.id,
            issued_at.saturating_add(3_700),
        ));

        let other = state
            .registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: None,
                prompt: "other".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        assert_eq!(
            TaskCapability::verify(&state.signing_key, &capability, &other.id, expired_now),
            Err(CapabilityError::WrongTask),
            "task audience is checked before the lifecycle expiry fallback"
        );
        assert!(!task_capability_authorizes(
            &state,
            &capability,
            &other.id,
            expired_now,
        ));

        state.registry.mark_reaped(&session.id).unwrap();
        assert!(!task_capability_authorizes(
            &state,
            &capability,
            &session.id,
            expired_now,
        ));
    }

    fn unique_test_path(name: &str) -> std::path::PathBuf {
        // nanos alone collide when two tests start in the same nanosecond under parallel
        // execution → same dir → same SQLite file → "database is locked" flake. Add a
        // process-wide atomic counter so every test gets a genuinely unique root.
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_nanos();
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("webai-dispatch-api-test-{name}-{nanos}-{seq}"))
    }

    fn test_config_with_token(token: Option<&str>) -> AppConfig {
        let root = unique_test_path("server");
        fs::create_dir_all(&root).expect("create temp root");
        let mut config = AppConfig::default();
        config.storage.db_path = root.join("webai.sqlite3");
        config.storage.runtime_dir = root.join("runs");
        config.storage.archive_dir = root.join("archive");
        config.storage.downloads_dir = root.join("downloads");
        config.providers.nvidia_models_path = root.join("nvidia-models.toml");
        config.providers.nvidia_env_path = root.join("nvidia.env");
        config.providers.chatgpt_runner_path = root.join("checkpoint_chatgpt.py");
        config.providers.gemini_script_path = root.join("gemini_web.py");
        // API tests do not launch web runners; keep bootstrap independent of local
        // rust_ts runner/gate installation now that bootstrap preflights rust_ts.
        config.runner.chatgpt_engine = "python".to_string();
        config.runner.gemini_engine = "python".to_string();
        config.providers.runner = config.runner.clone();
        config.server.auth_token_file = Some(root.join("auth-token"));
        // keep bootstrap's new secret-file creation inside the temp root (hermetic tests).
        config.server.operator_token_file = Some(root.join("operator-token"));
        config.server.service_token_file = Some(root.join("service-token"));
        config.server.signing_key_file = Some(root.join("lease-key"));
        if let Some(token) = token {
            fs::write(
                config.server.auth_token_file.as_ref().expect("token path"),
                format!("{token}\n"),
            )
            .expect("write auth token");
        }
        config
    }

    #[test]
    fn provider_set_applies_runner_config_engine_and_gate_bin() {
        // Regression: ProviderSet::new must thread the [runner] table (engine, node_path,
        // ts_runner_script, gate_bin) into the providers. A prior version used the bare
        // ChatGptProvider::new, which silently used RunnerConfig::default() — dropping the
        // configured gate_bin (→ webai-gate ENOENT) and ts_runner_script (→ a non-existent
        // staged default), so every daemon-driven rust_ts run failed to launch.
        let mut config = test_config_with_token(None);
        config.runner.chatgpt_engine = "rust_ts".to_string();
        config.runner.gemini_engine = "python".to_string();
        config.runner.ts_runner_script = std::path::PathBuf::from("/opt/custom/runner/src/cli.ts");
        config.runner.gate_bin = Some(std::path::PathBuf::from("/opt/custom/webai-gate"));
        // Deliberately leave providers.runner stale. ProviderSet::new has the full
        // AppConfig and must copy config.runner itself, so direct bootstrap/test
        // construction cannot reintroduce BUG A.
        config.providers.runner.chatgpt_engine = "python".to_string();
        config.providers.runner.ts_runner_script =
            std::path::PathBuf::from("/stale/runner/src/cli.ts");
        config.providers.runner.gate_bin = None;

        let providers = ProviderSet::new(&config);
        assert_eq!(providers.chatgpt.chatgpt_engine(), "rust_ts");
        assert_eq!(
            providers.chatgpt.ts_runner_script(),
            &std::path::PathBuf::from("/opt/custom/runner/src/cli.ts")
        );
        assert_eq!(
            providers.chatgpt.gate_bin(),
            Some(std::path::Path::new("/opt/custom/webai-gate"))
        );
    }

    struct TestServer {
        base_url: String,
        service_token: String,
        operator_token: Option<String>,
        signing_key: Arc<[u8]>,
        registry: Arc<Registry>,
        handle: tokio::task::JoinHandle<()>,
    }

    /// `operator` is written to the auth-token file; `load_operator_token` migrates it to the
    /// operator credential (so Some => operator surface enabled, None => operator surface 503).
    /// The service token + signing key are auto-created by bootstrap regardless.
    async fn spawn_test_server(operator: Option<&str>) -> TestServer {
        let state =
            AppState::bootstrap(test_config_with_token(operator)).expect("bootstrap test state");
        let service_token = state.service_token.to_string();
        let operator_token = state.operator_token.as_ref().map(|t| t.to_string());
        let signing_key = state.signing_key.clone();
        let registry = state.registry.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let addr = listener.local_addr().expect("test listener addr");
        let app = build_router(state).into_make_service_with_connect_info::<SocketAddr>();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve test router");
        });
        let base_url = format!("http://{addr}");
        // Wait until the spawned server is actually accepting before returning, so the
        // first client request can't race ahead of `axum::serve` (intermittent connection
        // refusal under parallel test load). /healthz is public.
        let probe = reqwest::Client::new();
        for _ in 0..100 {
            if probe
                .get(format!("{base_url}/healthz"))
                .send()
                .await
                .is_ok()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        TestServer {
            base_url,
            service_token,
            operator_token,
            signing_key,
            registry,
            handle,
        }
    }

    fn implement_lease(signing_key: &Arc<[u8]>) -> String {
        let issuer = TestLeaseIssuer::new(signing_key.clone());
        issuer.issue(
            LeaseRequest {
                workflow_id: "wf1".into(),
                approval_epoch: 0,
                plan_revision: "plan-r1".into(),
                baseline_commit: "abc123".into(),
                transition: LeaseTransition::Implement {
                    stage_id: 1,
                    attempt_id: 1,
                    expected_parent: "abc123".into(),
                    task_id: "task-impl".into(),
                    required_receipts: vec!["plan-accepted".into()],
                },
            },
            Duration::from_secs(300),
        )
    }

    fn review_lease(signing_key: &Arc<[u8]>) -> String {
        let issuer = TestLeaseIssuer::new(signing_key.clone());
        issuer.issue(
            LeaseRequest {
                workflow_id: "wf1".into(),
                approval_epoch: 0,
                plan_revision: "plan-r1".into(),
                baseline_commit: "abc123".into(),
                transition: LeaseTransition::Review {
                    stage_id: 1,
                    impl_task_id: "task-impl".into(),
                    result_commit: "def456".into(),
                    task_id: "task-review".into(),
                },
            },
            Duration::from_secs(300),
        )
    }

    async fn post_submit(
        srv: &TestServer,
        body: serde_json::Value,
        bearer: Option<&str>,
        lease: Option<&str>,
        parent_cap: Option<&str>,
    ) -> reqwest::Response {
        let mut req = reqwest::Client::new()
            .post(format!("{}/v1/tasks", srv.base_url))
            .json(&body);
        if let Some(b) = bearer {
            req = req.bearer_auth(b);
        }
        if let Some(l) = lease {
            req = req.header(wire::HEADER_WORKFLOW_LEASE, l);
        }
        if let Some(c) = parent_cap {
            req = req.header(wire::HEADER_TASK_CAPABILITY, c);
        }
        req.send().await.expect("submit")
    }

    #[tokio::test]
    async fn healthz_is_not_auth_protected() {
        let srv = spawn_test_server(Some("secret-token")).await;
        let response = reqwest::Client::new()
            .get(format!("{}/healthz", srv.base_url))
            .header("x-forwarded-for", "100.64.0.10")
            .bearer_auth("wrong-token")
            .send()
            .await
            .expect("request healthz");
        srv.handle.abort();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn thinking_connector_profile_requires_signed_intermediate_capability() {
        let srv = spawn_test_server(Some("operator-token")).await;
        let client = reqwest::Client::new();
        let body = json!({
            "provider": "chatgpt",
            "model": "chatgpt-thinking-max",
            "prompt": "@GitHub\nprepare connectors",
            "attachments": [],
            "one_shot": true,
            "intent": "ask"
        });

        let missing = client
            .post(format!("{}/v1/tasks", srv.base_url))
            .bearer_auth(&srv.service_token)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);

        let capability = TaskCapability::mint(
            &srv.signing_key,
            wire::CONNECTOR_INTERMEDIATE_AUDIENCE,
            Duration::from_secs(300),
        );
        let accepted = client
            .post(format!("{}/v1/tasks", srv.base_url))
            .bearer_auth(&srv.service_token)
            .header(wire::HEADER_CONNECTOR_INTERMEDIATE_CAPABILITY, &capability)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(accepted.status(), StatusCode::CREATED);
        let accepted: serde_json::Value = accepted.json().await.unwrap();
        let task_id = accepted["task_id"].as_str().unwrap();
        srv.registry
            .force_model_alias_for_test(task_id, Some("chatgpt-pro"))
            .unwrap();
        let result = client
            .get(format!("{}/v1/tasks/{}/result", srv.base_url, task_id))
            .header(
                wire::HEADER_TASK_CAPABILITY,
                accepted["capability"].as_str().unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(result.status(), StatusCode::OK);
        assert_eq!(
            result.json::<serde_json::Value>().await.unwrap()["result_role"],
            "connector-intermediate"
        );

        let wrong_role = client
            .post(format!("{}/v1/tasks", srv.base_url))
            .bearer_auth(&srv.service_token)
            .header(wire::HEADER_CONNECTOR_INTERMEDIATE_CAPABILITY, &capability)
            .json(&json!({
                "provider": "chatgpt",
                "model": "chatgpt-pro",
                "prompt": "ordinary final answer",
                "attachments": [],
                "one_shot": true,
                "intent": "ask"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(wrong_role.status(), StatusCode::BAD_REQUEST);
        srv.handle.abort();
    }

    #[tokio::test]
    async fn task_submit_idempotency_replays_one_task_and_conflicts_on_body_change() {
        let srv = spawn_test_server(Some("operator-token")).await;
        let client = reqwest::Client::new();
        let key = "gateway-test-0000000000000001";
        let body = json!({
            "client_turn_id": key,
            "provider": "chatgpt",
            "prompt": "idempotent ask",
            "attachments": [],
            "one_shot": true,
            "intent": "ask"
        });

        let first = client
            .post(format!("{}/v1/tasks", srv.base_url))
            .bearer_auth(&srv.service_token)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::CREATED);
        let first: serde_json::Value = first.json().await.unwrap();

        let replay = client
            .post(format!("{}/v1/tasks", srv.base_url))
            .bearer_auth(&srv.service_token)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::OK);
        let replay: serde_json::Value = replay.json().await.unwrap();
        assert_eq!(first["task_id"], replay["task_id"]);
        assert_eq!(replay["client_turn_id"], key);
        assert_eq!(first["request_sha256"], replay["request_sha256"]);
        assert!(replay["capability"].as_str().is_some_and(|v| !v.is_empty()));

        let conflict = client
            .post(format!("{}/v1/tasks", srv.base_url))
            .bearer_auth(&srv.service_token)
            .json(&json!({
                "client_turn_id": key,
                "provider": "chatgpt",
                "prompt": "different ask",
                "attachments": [],
                "one_shot": true,
                "intent": "ask"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(conflict.status(), StatusCode::CONFLICT);

        srv.handle.abort();
    }

    #[tokio::test]
    async fn submission_recovery_returns_only_the_digest_bound_existing_task() {
        let srv = spawn_test_server(Some("operator-token")).await;
        let client = reqwest::Client::new();
        let key = "gateway-recovery-00000000000001";
        let body = json!({
            "client_turn_id": key,
            "provider": "chatgpt",
            "prompt": "recover accepted ask",
            "attachments": [],
            "one_shot": true,
            "intent": "ask"
        });
        let submitted = client
            .post(format!("{}/v1/tasks", srv.base_url))
            .bearer_auth(&srv.service_token)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(submitted.status(), StatusCode::CREATED);
        let submitted: serde_json::Value = submitted.json().await.unwrap();
        let request_sha256 = submitted["request_sha256"]
            .as_str()
            .expect("submit response carries canonical request digest")
            .to_string();

        let recovered = client
            .post(format!("{}/v1/submissions/recover", srv.base_url))
            .bearer_auth(&srv.service_token)
            .json(&json!({
                "client_turn_id": key,
                "request_sha256": request_sha256.to_ascii_uppercase()
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(recovered.status(), StatusCode::OK);
        let recovered: serde_json::Value = recovered.json().await.unwrap();
        assert_eq!(submitted["task_id"], recovered["task_id"]);
        assert_eq!(recovered["client_turn_id"], key);
        assert_eq!(recovered["request_sha256"], submitted["request_sha256"]);
        assert!(recovered["capability"]
            .as_str()
            .is_some_and(|value| !value.is_empty()));

        let conflict = client
            .post(format!("{}/v1/submissions/recover", srv.base_url))
            .bearer_auth(&srv.service_token)
            .json(&json!({
                "idempotency_key": key,
                "request_sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(conflict.status(), StatusCode::CONFLICT);

        let missing = client
            .post(format!("{}/v1/submissions/recover", srv.base_url))
            .bearer_auth(&srv.service_token)
            .json(&json!({
                "idempotency_key": "gateway-recovery-missing-000001",
                "request_sha256": request_sha256
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        srv.handle.abort();
    }

    #[tokio::test]
    async fn followup_client_turn_id_replays_and_recovers_the_same_active_child() {
        let srv = spawn_test_server(None).await;
        let service = srv.service_token.clone();
        let client = reqwest::Client::new();

        let parent = post_submit(
            &srv,
            json!({
                "provider": "chatgpt",
                "prompt": "parent turn",
                "intent": "ask",
                "expects_followup": true
            }),
            Some(&service),
            None,
            None,
        )
        .await;
        assert_eq!(parent.status(), StatusCode::CREATED);
        let parent: serde_json::Value = parent.json().await.unwrap();
        let parent_id = parent["task_id"].as_str().unwrap();
        let parent_capability = parent["capability"].as_str().unwrap();

        srv.registry.mark_running(parent_id).unwrap();
        srv.registry
            .mark_tab_open(parent_id, Some("2099-08-01T12:00:00Z".to_string()))
            .unwrap();
        srv.registry
            .mark_done(parent_id, None, "parent complete".to_string(), None)
            .unwrap();

        let turn_id = "gateway-followup-turn-0000000001";
        let body = json!({
            "client_turn_id": turn_id,
            "provider": "chatgpt",
            "prompt": "follow-up turn",
            "parent_task_id": parent_id,
            "intent": "ask"
        });
        let first = post_submit(
            &srv,
            body.clone(),
            Some(&service),
            None,
            Some(parent_capability),
        )
        .await;
        assert_eq!(first.status(), StatusCode::CREATED);
        let first: serde_json::Value = first.json().await.unwrap();

        let replay = post_submit(&srv, body, Some(&service), None, Some(parent_capability)).await;
        assert_eq!(replay.status(), StatusCode::OK);
        let replay: serde_json::Value = replay.json().await.unwrap();
        assert_eq!(first["task_id"], replay["task_id"]);
        assert_eq!(first["request_sha256"], replay["request_sha256"]);
        assert_eq!(replay["client_turn_id"], turn_id);

        let recovered = client
            .post(format!("{}/v1/submissions/recover", srv.base_url))
            .bearer_auth(&service)
            .json(&json!({
                "client_turn_id": turn_id,
                "request_sha256": first["request_sha256"]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(recovered.status(), StatusCode::OK);
        let recovered: serde_json::Value = recovered.json().await.unwrap();
        assert_eq!(first["task_id"], recovered["task_id"]);

        let conflict = post_submit(
            &srv,
            json!({
                "client_turn_id": turn_id,
                "provider": "chatgpt",
                "prompt": "different follow-up",
                "parent_task_id": parent_id,
                "intent": "ask"
            }),
            Some(&service),
            None,
            Some(parent_capability),
        )
        .await;
        assert_eq!(conflict.status(), StatusCode::CONFLICT);

        srv.handle.abort();
    }

    #[tokio::test]
    async fn result_objects_are_typed_integrity_checked_and_task_capability_bound() {
        let srv = spawn_test_server(None).await;
        let client = reqwest::Client::new();
        let out_dir = unique_test_path("typed-result-objects");
        let downloads = out_dir.join("downloads");
        fs::create_dir_all(&downloads).unwrap();
        let filename = "autopilot-response.zip";
        let path = downloads.join(filename);
        let body = b"PK\x03\x04task-bound-object";
        fs::write(&path, body).unwrap();
        let digest = format!("{:x}", Sha256::digest(body));

        let session = srv
            .registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: Some("chatgpt-pro".to_string()),
                prompt: "typed object result".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        srv.registry.mark_running(&session.id).unwrap();
        srv.registry
            .mark_done(
                &session.id,
                Some("chatgpt-pro".to_string()),
                "done".to_string(),
                Some(out_dir.to_string_lossy().to_string()),
            )
            .unwrap();
        fs::write(
            out_dir.join("status.json"),
            serde_json::to_vec(&json!({
                "status": "done",
                "assistant_turn_id": "conversation-turn-42",
                "conversation_url": "https://chatgpt.com/c/typed-object-test",
                "conversation_title": "Typed object test",
                "conversation_verified": true,
                "result_objects": [{
                    "filename": filename,
                    "media_type": "application/zip",
                    "size_bytes": body.len(),
                    "sha256": digest,
                    "assistant_turn_id": "conversation-turn-42",
                    "path": path.to_string_lossy()
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        let capability =
            TaskCapability::mint(&srv.signing_key, &session.id, Duration::from_secs(300));

        let result = client
            .get(format!("{}/v1/tasks/{}/result", srv.base_url, session.id))
            .header(wire::HEADER_TASK_CAPABILITY, &capability)
            .send()
            .await
            .unwrap();
        assert_eq!(result.status(), StatusCode::OK);
        let result: serde_json::Value = result.json().await.unwrap();
        assert_eq!(result["objects"][0]["filename"], filename);
        assert_eq!(result["objects"][0]["sha256"], digest);
        assert_eq!(
            result["objects"][0]["assistant_turn_id"],
            "conversation-turn-42"
        );
        assert_eq!(result["conversation_handle"]["verified"], true);

        let object_url = format!(
            "{}/v1/tasks/{}/objects/{filename}",
            srv.base_url, session.id
        );
        let no_capability = client.get(&object_url).send().await.unwrap();
        assert_eq!(no_capability.status(), StatusCode::UNAUTHORIZED);
        let downloaded = client
            .get(&object_url)
            .header(wire::HEADER_TASK_CAPABILITY, &capability)
            .send()
            .await
            .unwrap();
        assert_eq!(downloaded.status(), StatusCode::OK);
        assert_eq!(
            downloaded.headers()[header::CONTENT_TYPE],
            "application/zip"
        );
        assert_eq!(downloaded.bytes().await.unwrap().as_ref(), body);

        fs::write(&path, b"tampered").unwrap();
        let tampered = client
            .get(&object_url)
            .header(wire::HEADER_TASK_CAPABILITY, &capability)
            .send()
            .await
            .unwrap();
        assert_eq!(tampered.status(), StatusCode::INTERNAL_SERVER_ERROR);

        srv.handle.abort();
        let _ = fs::remove_dir_all(out_dir);
    }

    #[tokio::test]
    async fn v1_status_reports_db_and_runner_config() {
        let srv = spawn_test_server(Some("op-token")).await;
        let response = reqwest::Client::new()
            .get(format!("{}/v1/status", srv.base_url))
            .bearer_auth("op-token")
            .send()
            .await
            .expect("request v1 status");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response
            .json::<serde_json::Value>()
            .await
            .expect("status json");
        srv.handle.abort();

        assert_eq!(body["service"], "webai-dispatch");
        assert_eq!(body["db"]["ok"], true);
        assert_eq!(body["runner"]["chatgpt_engine"], "python");
    }

    // ---- Three-surface router enforcement -------------------------------------------------

    #[tokio::test]
    async fn anonymous_post_v1_tasks_denied() {
        let srv = spawn_test_server(None).await;
        let response = post_submit(
            &srv,
            json!({"provider": "chatgpt", "prompt": "x"}),
            None,
            None,
            None,
        )
        .await;
        srv.handle.abort();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn service_token_implement_without_lease_uses_default_path() {
        let srv = spawn_test_server(None).await;
        let service = srv.service_token.clone();
        let response = post_submit(
            &srv,
            json!({"provider": "chatgpt", "prompt": "x", "intent": "implement"}),
            Some(&service),
            None,
            None,
        )
        .await;
        srv.handle.abort();
        assert_eq!(response.status(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn valid_implement_lease_returns_created_with_capability() {
        let srv = spawn_test_server(None).await;
        let service = srv.service_token.clone();
        let lease = implement_lease(&srv.signing_key);
        let response = post_submit(
            &srv,
            json!({"provider": "chatgpt", "prompt": "build", "intent": "implement"}),
            Some(&service),
            Some(&lease),
            None,
        )
        .await;
        let status = response.status();
        let body = response
            .json::<serde_json::Value>()
            .await
            .expect("submit json");
        srv.handle.abort();
        assert_eq!(status, StatusCode::CREATED);
        assert!(
            body["task_id"].as_str().is_some_and(|s| !s.is_empty()),
            "missing task_id: {body}"
        );
        assert!(
            body["capability"].as_str().is_some_and(|s| !s.is_empty()),
            "missing capability: {body}"
        );
    }

    #[tokio::test]
    async fn ask_intent_needs_no_lease() {
        let srv = spawn_test_server(None).await;
        let service = srv.service_token.clone();
        let response = post_submit(
            &srv,
            json!({"provider": "chatgpt", "prompt": "question?", "intent": "ask"}),
            Some(&service),
            None,
            None,
        )
        .await;
        let status = response.status();
        let body = response
            .json::<serde_json::Value>()
            .await
            .expect("submit json");
        srv.handle.abort();
        assert_eq!(status, StatusCode::CREATED);
        assert!(
            body["capability"].as_str().is_some_and(|s| !s.is_empty()),
            "missing capability: {body}"
        );
    }

    #[tokio::test]
    async fn unknown_intent_is_rejected() {
        let srv = spawn_test_server(None).await;
        let service = srv.service_token.clone();
        let response = post_submit(
            &srv,
            json!({"provider": "chatgpt", "prompt": "x", "intent": "deploy"}),
            Some(&service),
            None,
            None,
        )
        .await;
        srv.handle.abort();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn per_task_routes_require_capability() {
        let srv = spawn_test_server(None).await;
        let service = srv.service_token.clone();
        let client = reqwest::Client::new();

        // Submit an `ask` task and capture its id + capability.
        let submit = post_submit(
            &srv,
            json!({"provider": "chatgpt", "prompt": "q", "intent": "ask"}),
            Some(&service),
            None,
            None,
        )
        .await;
        assert_eq!(submit.status(), StatusCode::CREATED);
        let body = submit
            .json::<serde_json::Value>()
            .await
            .expect("submit json");
        let task_id = body["task_id"].as_str().expect("task_id").to_string();
        let capability = body["capability"].as_str().expect("capability").to_string();

        // status without a capability header → 401.
        let no_cap = client
            .get(format!("{}/v1/tasks/{task_id}/status", srv.base_url))
            .send()
            .await
            .expect("status no cap");
        assert_eq!(no_cap.status(), StatusCode::UNAUTHORIZED);

        // status with the right capability → 200 + minimal shape.
        let ok = client
            .get(format!("{}/v1/tasks/{task_id}/status", srv.base_url))
            .header(wire::HEADER_TASK_CAPABILITY, &capability)
            .send()
            .await
            .expect("status with cap");
        assert_eq!(ok.status(), StatusCode::OK);
        let status_body = ok.json::<serde_json::Value>().await.expect("status json");
        assert!(status_body.get("task_id").is_some());
        assert!(status_body["state"].is_string());
        assert!(status_body["terminal"].is_boolean());
        assert!(status_body.get("prompt").is_none());
        assert!(status_body.get("out_dir").is_none());
        assert!(status_body.get("result_text").is_none());

        // status with a wrong-audience capability → 401.
        let wrong_cap =
            TaskCapability::mint(&srv.signing_key, "other-task", Duration::from_secs(300));
        let wrong = client
            .get(format!("{}/v1/tasks/{task_id}/status", srv.base_url))
            .header(wire::HEADER_TASK_CAPABILITY, &wrong_cap)
            .send()
            .await
            .expect("status wrong cap");
        assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);

        // result with the right capability → 200; without → 401.
        let result_ok = client
            .get(format!("{}/v1/tasks/{task_id}/result", srv.base_url))
            .header(wire::HEADER_TASK_CAPABILITY, &capability)
            .send()
            .await
            .expect("result with cap");
        assert_eq!(result_ok.status(), StatusCode::OK);
        let result_body = result_ok
            .json::<serde_json::Value>()
            .await
            .expect("result json");
        assert!(result_body.get("task_id").is_some());
        assert!(result_body.get("status").is_some());

        let result_no_cap = client
            .get(format!("{}/v1/tasks/{task_id}/result", srv.base_url))
            .send()
            .await
            .expect("result no cap");
        assert_eq!(result_no_cap.status(), StatusCode::UNAUTHORIZED);

        // cancel with the right capability → 200 minimal CancelAck.
        let cancel = client
            .post(format!("{}/v1/tasks/{task_id}/cancel", srv.base_url))
            .header(wire::HEADER_TASK_CAPABILITY, &capability)
            .send()
            .await
            .expect("cancel with cap");
        assert_eq!(cancel.status(), StatusCode::OK);
        let cancel_body = cancel
            .json::<serde_json::Value>()
            .await
            .expect("cancel json");
        assert!(cancel_body.get("task_id").is_some());
        assert!(cancel_body["state"].is_string());
        assert!(cancel_body["terminal"].is_boolean());
        assert!(cancel_body.get("prompt").is_none());

        srv.handle.abort();
    }

    #[tokio::test]
    async fn operator_surface_fails_closed_without_credential() {
        let srv = spawn_test_server(None).await;
        let client = reqwest::Client::new();

        let gets = ["/v1/status", "/metrics", "/v1/tasks", "/v1/tasks/anything"];
        for path in gets {
            let response = client
                .get(format!("{}{path}", srv.base_url))
                .send()
                .await
                .expect("operator get");
            assert_eq!(
                response.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "GET {path} must fail closed"
            );
        }

        let posts = [
            "/v1/reap-sweep",
            "/v1/tab-sweep",
            "/v1/orphan-tab-sweep",
            "/v1/reload",
        ];
        for path in posts {
            let response = client
                .post(format!("{}{path}", srv.base_url))
                .send()
                .await
                .expect("operator post");
            assert_eq!(
                response.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "POST {path} must fail closed"
            );
        }

        srv.handle.abort();
    }

    #[tokio::test]
    async fn operator_surface_rejects_wrong_token() {
        let srv = spawn_test_server(Some("op")).await;
        let response = reqwest::Client::new()
            .get(format!("{}/v1/status", srv.base_url))
            .bearer_auth("nope")
            .send()
            .await
            .expect("operator status wrong token");
        srv.handle.abort();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn operator_surface_accepts_correct_token() {
        let srv = spawn_test_server(Some("op")).await;
        // Exercise the operator credential the daemon actually bootstrapped (migrated from the
        // auth-token file), not just the literal we wrote.
        let token = srv
            .operator_token
            .clone()
            .expect("operator surface enabled");
        assert_eq!(token, "op");
        let client = reqwest::Client::new();

        let status = client
            .get(format!("{}/v1/status", srv.base_url))
            .bearer_auth(&token)
            .send()
            .await
            .expect("operator status");
        assert_eq!(status.status(), StatusCode::OK);

        let list = client
            .get(format!("{}/v1/tasks", srv.base_url))
            .bearer_auth(&token)
            .send()
            .await
            .expect("operator list");
        srv.handle.abort();
        assert_eq!(list.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn readiness_is_public_and_content_free() {
        let srv = spawn_test_server(None).await;
        let client = reqwest::Client::new();

        let readyz = client
            .get(format!("{}/readyz", srv.base_url))
            .send()
            .await
            .expect("readyz");
        assert_eq!(readyz.status(), StatusCode::OK);
        let ready_body = readyz
            .json::<serde_json::Value>()
            .await
            .expect("readyz json");
        assert_eq!(ready_body, json!({"ready": true}));
        assert!(ready_body.get("reason").is_none());
        assert!(ready_body.get("counts_by_state").is_none());
        assert!(ready_body.get("queue").is_none());
        assert!(ready_body.get("permit").is_none());

        let healthz = client
            .get(format!("{}/healthz", srv.base_url))
            .send()
            .await
            .expect("healthz");
        assert_eq!(healthz.status(), StatusCode::OK);
        let health_body = healthz
            .json::<serde_json::Value>()
            .await
            .expect("healthz json");
        assert!(health_body.get("reason").is_none());

        srv.handle.abort();
    }

    #[tokio::test]
    async fn followup_requires_parent_capability() {
        let srv = spawn_test_server(None).await;
        let service = srv.service_token.clone();

        // Submit a parent that expects a follow-up.
        let parent = post_submit(
            &srv,
            json!({
                "provider": "chatgpt",
                "prompt": "parent",
                "intent": "ask",
                "expects_followup": true
            }),
            Some(&service),
            None,
            None,
        )
        .await;
        assert_eq!(parent.status(), StatusCode::CREATED);
        let parent_body = parent
            .json::<serde_json::Value>()
            .await
            .expect("parent json");
        let parent_id = parent_body["task_id"]
            .as_str()
            .expect("parent id")
            .to_string();
        let parent_cap = parent_body["capability"]
            .as_str()
            .expect("parent capability")
            .to_string();

        // Follow-up with NO parent capability → 401.
        let no_cap = post_submit(
            &srv,
            json!({
                "provider": "chatgpt",
                "prompt": "more",
                "parent_task_id": parent_id,
                "intent": "ask"
            }),
            Some(&service),
            None,
            None,
        )
        .await;
        assert_eq!(no_cap.status(), StatusCode::UNAUTHORIZED);

        // Follow-up with a wrong-audience capability → 401.
        let wrong_cap =
            TaskCapability::mint(&srv.signing_key, "other-task", Duration::from_secs(300));
        let wrong = post_submit(
            &srv,
            json!({
                "provider": "chatgpt",
                "prompt": "more",
                "parent_task_id": parent_id,
                "intent": "ask"
            }),
            Some(&service),
            None,
            Some(&wrong_cap),
        )
        .await;
        assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);

        // Follow-up with the real parent capability: the gate passed; accept_followup may then
        // return a 4xx for a not-yet-settled parent — what matters is it is NOT 401.
        let gated = post_submit(
            &srv,
            json!({
                "provider": "chatgpt",
                "prompt": "more",
                "parent_task_id": parent_id,
                "intent": "ask"
            }),
            Some(&service),
            None,
            Some(&parent_cap),
        )
        .await;
        srv.handle.abort();
        assert_ne!(
            gated.status(),
            StatusCode::UNAUTHORIZED,
            "valid parent capability must pass the gate"
        );
    }

    #[tokio::test]
    async fn replayed_lease_is_rejected() {
        let srv = spawn_test_server(None).await;
        let service = srv.service_token.clone();
        let lease = implement_lease(&srv.signing_key);

        let first = post_submit(
            &srv,
            json!({"provider": "chatgpt", "prompt": "build", "intent": "implement"}),
            Some(&service),
            Some(&lease),
            None,
        )
        .await;
        assert_eq!(first.status(), StatusCode::CREATED);

        let second = post_submit(
            &srv,
            json!({"provider": "chatgpt", "prompt": "build", "intent": "implement"}),
            Some(&service),
            Some(&lease),
            None,
        )
        .await;
        srv.handle.abort();
        assert_eq!(second.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn wrong_transition_lease_is_rejected() {
        let srv = spawn_test_server(None).await;
        let service = srv.service_token.clone();
        let lease = review_lease(&srv.signing_key);

        let response = post_submit(
            &srv,
            json!({"provider": "chatgpt", "prompt": "build", "intent": "implement"}),
            Some(&service),
            Some(&lease),
            None,
        )
        .await;
        srv.handle.abort();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    /// FOLD/Defect 3 merge-mistake guard: every non-readiness route must reject an
    /// uncredentialed request (401 or 503, never 2xx). A missing layer on any route would
    /// surface here as a 2xx. Readiness routes must still be reachable unauth.
    #[tokio::test]
    async fn every_non_readiness_route_rejects_no_credential() {
        let srv = spawn_test_server(None).await;
        let client = reqwest::Client::new();

        // (method, path) for every non-readiness route.
        let post = client
            .post(format!("{}/v1/tasks", srv.base_url))
            .json(&json!({"provider": "chatgpt", "prompt": "x"}))
            .send()
            .await
            .expect("post submit");
        assert!(
            post.status() == StatusCode::UNAUTHORIZED
                || post.status() == StatusCode::SERVICE_UNAVAILABLE,
            "POST /v1/tasks leaked: {}",
            post.status()
        );

        let gets = [
            "/v1/tasks/nope/status",
            "/v1/tasks/nope/result",
            "/v1/tasks",
            "/v1/tasks/nope",
            "/v1/status",
            "/metrics",
        ];
        for path in gets {
            let response = client
                .get(format!("{}{path}", srv.base_url))
                .send()
                .await
                .expect("get route");
            assert!(
                response.status() == StatusCode::UNAUTHORIZED
                    || response.status() == StatusCode::SERVICE_UNAVAILABLE,
                "GET {path} leaked: {}",
                response.status()
            );
        }

        let posts = [
            "/v1/tasks/nope/cancel",
            "/v1/tasks/nope/confirm-done",
            "/v1/tasks/nope/keep-open",
            "/v1/reap-sweep",
            "/v1/tab-sweep",
            "/v1/orphan-tab-sweep",
            "/v1/reload",
        ];
        for path in posts {
            let response = client
                .post(format!("{}{path}", srv.base_url))
                .send()
                .await
                .expect("post route");
            assert!(
                response.status() == StatusCode::UNAUTHORIZED
                    || response.status() == StatusCode::SERVICE_UNAVAILABLE,
                "POST {path} leaked: {}",
                response.status()
            );
        }

        // The guard must not be satisfiable by locking everything: readiness stays public.
        let readyz = client
            .get(format!("{}/readyz", srv.base_url))
            .send()
            .await
            .expect("readyz");
        assert_eq!(readyz.status(), StatusCode::OK);
        let healthz = client
            .get(format!("{}/healthz", srv.base_url))
            .send()
            .await
            .expect("healthz");
        srv.handle.abort();
        assert_eq!(healthz.status(), StatusCode::OK);
    }

    /// Proves the per-method `route_layer` survived the `/v1/tasks` merge: POST is gated by the
    /// service layer (401 with no creds) while GET is gated by the operator layer (503 disabled).
    #[tokio::test]
    async fn same_path_method_split_preserves_layers() {
        let srv = spawn_test_server(None).await;
        let client = reqwest::Client::new();

        let post = client
            .post(format!("{}/v1/tasks", srv.base_url))
            .json(&json!({"provider": "chatgpt", "prompt": "x"}))
            .send()
            .await
            .expect("post submit");
        assert_eq!(post.status(), StatusCode::UNAUTHORIZED);

        let get = client
            .get(format!("{}/v1/tasks", srv.base_url))
            .send()
            .await
            .expect("get list");
        srv.handle.abort();
        assert_eq!(get.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    // ---- Stage 0: honest dispatch health -------------------------------------------------

    fn queued_record(id: &str, queued_at: &str, state: SessionState) -> SessionRecord {
        SessionRecord {
            id: id.to_string(),
            provider: ProviderKind::Chatgpt,
            model_alias: None,
            model_id: None,
            state,
            prompt: "q".to_string(),
            attachments: Vec::new(),
            out_dir: None,
            one_shot: true,
            expects_followup: false,
            parent_task_id: None,
            conversation_seq: 0,
            intent: None,
            queue_group_id: None,
            not_before: None,
            model_attempt: 1,
            retry_mode: None,
            mini_retry_reconstructable: true,
            tab_state: crate::session::TabState::None,
            tab_deadline: None,
            result_text: None,
            error_kind: None,
            error_message: None,
            created_at: queued_at.to_string(),
            queued_at: queued_at.to_string(),
            started_at: None,
            attempt_started_at: None,
            completed_at: None,
            updated_at: queued_at.to_string(),
            confirmed_at: None,
            reaped_at: None,
        }
    }

    #[test]
    fn queued_age_seconds_only_counts_queued_rows() {
        // A long-ago queued row reports a large positive age.
        let old = queued_record("t1", "2020-01-01T00:00:00Z", SessionState::Queued);
        let age = queued_age_seconds(&old).expect("queued row has an age");
        assert!(age > 60, "expected a large age, got {age}");

        // A running row (already dispatched, "Pro is thinking") is NOT counted as queued.
        let running = queued_record("t2", "2020-01-01T00:00:00Z", SessionState::Running);
        assert_eq!(queued_age_seconds(&running), None);

        // An unparseable timestamp yields None rather than panicking.
        let bad = queued_record("t3", "not-a-timestamp", SessionState::Queued);
        assert_eq!(queued_age_seconds(&bad), None);

        // A future timestamp clamps to 0, never underflows.
        let future = queued_record("t4", "2999-01-01T00:00:00Z", SessionState::Queued);
        assert_eq!(queued_age_seconds(&future), Some(0));
    }

    #[test]
    fn task_client_status_does_not_report_running_before_extension_claim() {
        let root = std::env::temp_dir().join(format!(
            "webai-client-status-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let mut record = queued_record(
            "task-extension",
            "2026-07-15T00:00:00Z",
            SessionState::Running,
        );
        record.out_dir = Some(root.to_string_lossy().to_string());

        std::fs::write(
            root.join("status.json"),
            r#"{"status":"waiting_for_extension"}"#,
        )
        .unwrap();
        assert_eq!(task_client_status(&record), "waiting_for_extension");

        std::fs::write(root.join("status.json"), r#"{"status":"running"}"#).unwrap();
        assert_eq!(task_client_status(&record), "running");

        // Runner status is attempt-local.  A retryable attempt may already have written `error`
        // while the durable task remains Running, so clients must keep polling.
        for terminal in ["error", "cancelled", "done", "confirmed", "reaped"] {
            std::fs::write(
                root.join("status.json"),
                format!(r#"{{"status":"{terminal}"}}"#),
            )
            .unwrap();
            assert_eq!(task_client_status(&record), "finalizing");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn classify_web_lane_wedge_distinguishes_leak_saturation_and_idle() {
        // No queued task → never wedged regardless of permits.
        assert_eq!(classify_web_lane_wedge(None, 0, 0, 3), None);
        // Queued but young (< threshold) → not yet wedged.
        assert_eq!(classify_web_lane_wedge(Some(10), 0, 0, 3), None);

        // Pre-acquire wedge: old queued task, a free permit, nothing dispatching.
        let pre = classify_web_lane_wedge(Some(QUEUE_WEDGE_THRESHOLD_SECONDS + 5), 1, 0, 3)
            .expect("free permit + starving queue is a pre-acquire wedge");
        assert!(pre.contains("pre-acquire wedge"));

        // Permit leak: old queued task, zero free permits, but web-lane running < cap.
        let leak = classify_web_lane_wedge(Some(QUEUE_WEDGE_THRESHOLD_SECONDS + 5), 0, 1, 3)
            .expect("zero permits + running<cap is a leak");
        assert!(leak.contains("leak"), "got: {leak}");

        // Genuine saturation: zero free permits AND web-lane running == cap → healthy (None).
        assert_eq!(
            classify_web_lane_wedge(Some(QUEUE_WEDGE_THRESHOLD_SECONDS + 5), 0, 3, 3),
            None
        );

        // ★ The first-review false-negative: 3 web permits LEAKED by terminal tasks while 3
        // Nvidia tasks run. A GLOBAL running count would be 3 == cap and wrongly read
        // "saturated". With the WEB-LANE running count (0 here), it correctly reports a leak.
        let lane_bug = classify_web_lane_wedge(Some(QUEUE_WEDGE_THRESHOLD_SECONDS + 5), 0, 0, 3)
            .expect("0 web-lane running with 0 free permits must be a leak, not saturation");
        assert!(lane_bug.contains("leak"), "got: {lane_bug}");
    }

    #[test]
    fn fresh_state_is_healthy_with_full_permits() {
        // A freshly bootstrapped daemon has an empty queue and all web permits free:
        // dispatch health must be ok (no false-positive degraded), and the snapshot must
        // expose the new capacity fields so a gateway can read them.
        let state = AppState::bootstrap(test_config_with_token(None)).expect("bootstrap");
        let health = compute_dispatch_health(&state);
        assert!(
            health.ok,
            "empty queue should be healthy: {:?}",
            health.reason
        );
        assert_eq!(health.status, "ok");
        assert_eq!(health.info.available_web, state.config.limits.active_web);
        assert_eq!(health.info.oldest_queued_age_seconds, None);
    }

    #[tokio::test]
    async fn healthz_ok_on_fresh_server_returns_200() {
        // /healthz is now State-aware (503 on degraded); a fresh server must still be 200 OK.
        let srv = spawn_test_server(None).await;
        let response = reqwest::Client::new()
            .get(format!("{}/healthz", srv.base_url))
            .send()
            .await
            .expect("request healthz");
        let status = response.status();
        let body = response
            .json::<serde_json::Value>()
            .await
            .expect("healthz json");
        srv.handle.abort();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["ok"], true);
        assert_eq!(body["status"], "ok");
    }

    #[tokio::test]
    async fn v1_status_exposes_dispatch_liveness_fields() {
        let srv = spawn_test_server(Some("op")).await;
        let response = reqwest::Client::new()
            .get(format!("{}/v1/status", srv.base_url))
            .bearer_auth("op")
            .send()
            .await
            .expect("request v1 status");
        let body = response
            .json::<serde_json::Value>()
            .await
            .expect("status json");
        srv.handle.abort();

        // New honest-health surface: dispatch.available_web + the snapshot object must be
        // present so the gateway can fail closed on a wedge.
        assert_eq!(body["status"], "ok");
        assert!(body["dispatch"]["available_web"].is_number());
        assert!(body["dispatch"]["snapshot"].is_object());
    }

    /// Stage H panic-observability + permit-RAII regression.
    ///
    /// A provider that PANICS while holding its queue permit must:
    ///   1. drive the task to a TERMINAL error state with error_kind="panic"
    ///      (NOT leave it stuck "running" as the lost-JoinHandle bug did), and
    ///   2. NOT leak the lane permit — the permit drops via RAII during the
    ///      panic unwind, so available permits return to their pre-dispatch count.
    #[tokio::test]
    async fn panicking_provider_marks_task_error_panic_and_releases_permit() {
        use crate::queue::QueueLane;
        use std::sync::atomic::Ordering;

        let config = test_config_with_token(None);
        // Use the NVIDIA lane: it is the non-web path, so the body goes
        // acquire -> mark_running -> (injected panic) without needing real
        // runtime dirs / tab metadata.
        let nvidia_cap = config.limits.active_nvidia;
        let state = AppState::bootstrap(config).expect("bootstrap test state");

        // Sanity: the lane starts fully available.
        assert_eq!(
            state.scheduler.available_permits(QueueLane::Nvidia),
            nvidia_cap,
            "lane should start with all permits free"
        );

        // Arm the fault injector: the body will panic at the provider-run point,
        // i.e. while the OwnedSemaphorePermit is held.
        state.panic_in_run.store(true, Ordering::SeqCst);
        // The observer's first terminal UPDATE then rolls back before COMMIT. It must retain
        // ownership, retry, and still leave the provider lane fully released.
        state.registry.inject_transition_failure_before_commit();

        let session = state
            .registry
            .create_session(NewSession {
                provider: ProviderKind::Nvidia,
                model_alias: None,
                prompt: "trigger a panic".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .expect("create queued session");
        let task_id = session.id.clone();

        state.spawn_session(session, None);

        // Wait for the observer task to record the panic terminal state.
        let mut final_record = None;
        for _ in 0..200 {
            let record = state.registry.get(&task_id).expect("session still present");
            if record.state.is_terminal() {
                final_record = Some(record);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let record = final_record.expect("task must reach a terminal state, not stay 'running'");
        assert_eq!(
            record.state,
            SessionState::Error,
            "panicked task must be terminal Error, not stuck running"
        );
        assert_eq!(
            record.error_kind.as_deref(),
            Some("panic"),
            "error_kind must be 'panic'"
        );

        // The permit must have been released by RAII during the unwind: poll
        // briefly because permit Drop and the DB write are not strictly ordered.
        let mut restored = false;
        for _ in 0..200 {
            if state.scheduler.available_permits(QueueLane::Nvidia) == nvidia_cap {
                restored = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            restored,
            "permit leaked: available nvidia permits did not return to {nvidia_cap} after panic"
        );
    }

    #[tokio::test]
    async fn transient_mark_running_busy_retries_and_starts_provider_exactly_once() {
        use crate::queue::QueueLane;
        use std::sync::atomic::Ordering;

        let mut config = test_config_with_token(None);
        config.limits.active_nvidia = 1;
        let state = AppState::bootstrap(config).unwrap();
        state.registry.inject_mark_running_busy_failures(2);
        state.panic_in_run.store(true, Ordering::SeqCst);
        let session = state
            .registry
            .create_session(NewSession {
                provider: ProviderKind::Nvidia,
                model_alias: None,
                prompt: "transient mark_running busy".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        let task_id = session.id.clone();
        state.spawn_session(session, None);

        for _ in 0..200 {
            if state.registry.get(&task_id).unwrap().state.is_terminal() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let record = state.registry.get(&task_id).unwrap();
        assert_eq!(record.state, SessionState::Error);
        assert_eq!(record.error_kind.as_deref(), Some("panic"));
        assert_eq!(state.provider_run_attempts.load(Ordering::SeqCst), 1);
        assert_eq!(state.scheduler.available_permits(QueueLane::Nvidia), 1);
    }

    #[tokio::test]
    async fn exhausted_mark_running_busy_terminalizes_without_starting_provider() {
        use crate::queue::QueueLane;
        use std::sync::atomic::Ordering;

        let mut config = test_config_with_token(None);
        config.limits.active_nvidia = 1;
        let state = AppState::bootstrap(config).unwrap();
        state
            .registry
            .inject_mark_running_busy_failures(MARK_RUNNING_MAX_ATTEMPTS);
        let session = state
            .registry
            .create_session(NewSession {
                provider: ProviderKind::Nvidia,
                model_alias: None,
                prompt: "persistent mark_running busy".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        let task_id = session.id.clone();
        state.spawn_session(session, None);

        for _ in 0..200 {
            if state.registry.get(&task_id).unwrap().state.is_terminal() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let record = state.registry.get(&task_id).unwrap();
        assert_eq!(record.state, SessionState::Error);
        assert_eq!(record.error_kind.as_deref(), Some("mark_running"));
        assert_eq!(state.provider_run_attempts.load(Ordering::SeqCst), 0);
        assert_eq!(state.scheduler.available_permits(QueueLane::Nvidia), 1);
    }

    #[tokio::test]
    async fn queued_and_deferred_cancellation_reach_cancelled_without_using_a_permit() {
        use crate::queue::QueueLane;

        let mut config = test_config_with_token(None);
        config.limits.active_nvidia = 1;
        let state = AppState::bootstrap(config).expect("bootstrap");
        let held = state
            .scheduler
            .acquire_for_provider(ProviderKind::Nvidia)
            .await
            .expect("hold only permit");
        let queued = state
            .registry
            .create_session(NewSession {
                provider: ProviderKind::Nvidia,
                model_alias: None,
                prompt: "queued cancellation".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        state.spawn_session(queued.clone(), None);
        let ack = cancel_task(State(state.clone()), Path(queued.id.clone()))
            .await
            .expect("request queued cancellation")
            .0;
        assert_eq!(ack.state, SessionState::Cancelling);
        assert!(!ack.terminal);
        for _ in 0..100 {
            if state.registry.get(&queued.id).unwrap().state == SessionState::Cancelled {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            state.registry.get(&queued.id).unwrap().state,
            SessionState::Cancelled
        );
        assert_eq!(state.scheduler.available_permits(QueueLane::Nvidia), 0);
        drop(held);

        let deferred = state
            .registry
            .create_session(NewSession {
                provider: ProviderKind::Nvidia,
                model_alias: None,
                prompt: "deferred cancellation".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        state.registry.mark_running(&deferred.id).unwrap();
        let due = (Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
        let deferred = state
            .registry
            .mark_deferred(&deferred.id, &due, "atlas_mini", 2)
            .unwrap();
        state.schedule_deferred(deferred.clone());
        let _ = cancel_task(State(state.clone()), Path(deferred.id.clone()))
            .await
            .expect("request deferred cancellation");
        for _ in 0..100 {
            if state.registry.get(&deferred.id).unwrap().state == SessionState::Cancelled {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            state.registry.get(&deferred.id).unwrap().state,
            SessionState::Cancelled
        );
        assert_eq!(state.scheduler.available_permits(QueueLane::Nvidia), 1);
    }

    // ---- Stage I: Prometheus /metrics + running-age degraded health ----------------------

    /// Build a running web-lane record whose `started_at` is `age_seconds` in the past.
    fn running_web_record(id: &str, age_seconds: i64) -> SessionRecord {
        let started = Utc::now() - chrono::Duration::seconds(age_seconds);
        let started_rfc = started.to_rfc3339_opts(SecondsFormat::Secs, true);
        let mut record = queued_record(id, &started_rfc, SessionState::Running);
        record.provider = ProviderKind::Chatgpt;
        record.started_at = Some(started_rfc);
        record
    }

    #[test]
    fn running_age_seconds_only_counts_running_rows_with_started_at() {
        // A long-ago started running row reports a large positive age.
        let old = running_web_record("r1", 3600);
        let age = running_age_seconds(&old).expect("running row with started_at has an age");
        assert!(age > 3000, "expected a large age, got {age}");

        // A queued row (not yet running) is not counted.
        let queued = queued_record("r2", "2020-01-01T00:00:00Z", SessionState::Queued);
        assert_eq!(running_age_seconds(&queued), None);

        // A running row missing started_at yields None rather than panicking.
        let mut no_start = running_web_record("r3", 100);
        no_start.started_at = None;
        assert_eq!(running_age_seconds(&no_start), None);

        // Unparseable started_at yields None.
        let mut bad = running_web_record("r4", 100);
        bad.started_at = Some("not-a-timestamp".to_string());
        assert_eq!(running_age_seconds(&bad), None);
    }

    #[test]
    fn classify_running_web_wedge_flags_only_overbudget_running_tasks() {
        // chatgpt_max_wait_minutes default 155 → 9300s; + 300s grace = 9600s budget here.
        let budget = 155 * 60 + RUNNING_WEDGE_GRACE_SECONDS;

        // No running task age at all → never wedged.
        assert_eq!(classify_running_web_wedge(None, 0, budget), None);

        // ★ Normal saturation: a task running well within budget, even when running==cap, is
        // HEALTHY. Age — not permit count or running==cap — is what distinguishes busy from
        // wedged, so a busy-but-young lane must stay healthy.
        assert_eq!(classify_running_web_wedge(Some(60), 3, budget), None);
        // Right at the budget boundary is still healthy (strictly greater required).
        assert_eq!(classify_running_web_wedge(Some(budget), 1, budget), None);

        // ★ Wedged: the oldest running web task has blown past the budget while holding a permit.
        let wedged = classify_running_web_wedge(Some(budget + 1), 1, budget)
            .expect("over-budget running web task with a held permit is wedged");
        assert!(wedged.contains("wedged past its budget"), "got: {wedged}");

        // Over budget but nothing actually running (count 0): not fired (no permit at stake).
        assert_eq!(
            classify_running_web_wedge(Some(budget + 100), 0, budget),
            None
        );
    }

    #[test]
    fn is_pro_activity_reject_matches_only_new_runner_kind() {
        assert!(is_pro_activity_reject(&ProviderError::RunnerError {
            kind: "pro-activity-reject".to_string(),
            message: "Activity did not report Pro thinking".to_string(),
        }));
        assert!(!is_pro_activity_reject(&ProviderError::RunnerError {
            kind: "think_stall".to_string(),
            message: "stalled".to_string(),
        }));
        assert!(!is_pro_activity_reject(&ProviderError::MissingText));
    }

    #[tokio::test]
    async fn metrics_endpoint_returns_prometheus_text_with_permit_gauge() {
        // (a) /metrics responds text/plain; version=0.0.4 and the body contains the permit gauge.
        let srv = spawn_test_server(Some("op")).await;
        let response = reqwest::Client::new()
            .get(format!("{}/metrics", srv.base_url))
            .bearer_auth("op")
            .send()
            .await
            .expect("request /metrics");
        let status = response.status();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let body = response.text().await.expect("metrics body");
        srv.handle.abort();

        assert_eq!(status, StatusCode::OK);
        assert_eq!(content_type, "text/plain; version=0.0.4");
        assert!(
            body.contains("webai_web_permits_available"),
            "exposition must include the web-permit gauge; got:\n{body}"
        );
        // The fixed 6-state series must always be present (cardinality contract).
        assert!(
            body.contains("webai_tasks_by_state{state=\"queued\"}"),
            "got:\n{body}"
        );
        // No task_id label must ever appear (cardinality HARD rule).
        assert!(
            !body.contains("task_id"),
            "exposition leaked a task_id label:\n{body}"
        );
    }

    #[tokio::test]
    async fn terminal_error_increments_terminal_errors_counter() {
        // (b) A task that ends in `error` increments webai_terminal_errors_total{kind=...} by 1.
        // An NVIDIA task with no models file deterministically fails with ProviderError::ModelConfig
        // → kind="model_config", driving the in-body terminalization counter.
        let state = AppState::bootstrap(test_config_with_token(Some("op"))).expect("bootstrap");
        let operator_token = state
            .operator_token
            .as_ref()
            .map(|t| t.to_string())
            .expect("operator token configured");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let app = build_router(state.clone()).into_make_service_with_connect_info::<SocketAddr>();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });
        let base_url = format!("http://{addr}");
        let client = reqwest::Client::new();
        for _ in 0..100 {
            if client
                .get(format!("{base_url}/healthz"))
                .send()
                .await
                .is_ok()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let session = state
            .registry
            .create_session(NewSession {
                provider: ProviderKind::Nvidia,
                model_alias: None,
                prompt: "trigger model_config error".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .expect("create session");
        let task_id = session.id.clone();
        state.spawn_session(session, None);

        // Wait for the task to terminalize as error.
        let mut terminal = false;
        for _ in 0..300 {
            let record = state.registry.get(&task_id).expect("present");
            if record.state == SessionState::Error {
                assert_eq!(record.error_kind.as_deref(), Some("model_config"));
                terminal = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            terminal,
            "nvidia task with no models file must terminalize as error"
        );

        let body = client
            .get(format!("{base_url}/metrics"))
            .bearer_auth(&operator_token)
            .send()
            .await
            .expect("request /metrics")
            .text()
            .await
            .expect("metrics body");
        server.abort();

        assert!(
            body.contains("webai_terminal_errors_total{kind=\"model_config\"} 1"),
            "expected exactly one model_config terminal error; got:\n{body}"
        );
    }

    #[test]
    fn running_web_overbudget_flips_health_degraded_while_saturation_stays_healthy() {
        // (c) A web task Running past chatgpt_max_wait_minutes + grace flips compute_dispatch_health
        // to degraded, while a normally-saturated lane (running==cap, within budget) stays HEALTHY.
        let mut config = test_config_with_token(None);
        // Small, deterministic budget: 1 minute max_wait → budget = 60 + grace seconds.
        config.providers.chatgpt_max_wait_minutes = 1;
        config.limits.active_web = 1;
        let budget = 60 + RUNNING_WEDGE_GRACE_SECONDS;
        let state = AppState::bootstrap(config).expect("bootstrap");

        // --- Case 1: a normally-running, saturated lane (running==cap, well within budget). ---
        let busy = state
            .registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: None,
                prompt: "busy".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .expect("create busy session");
        // Mark running with a fresh started_at (now) → young age, saturates the single web slot.
        state
            .registry
            .mark_running(&busy.id)
            .expect("mark busy running");
        let health = compute_dispatch_health(&state);
        assert!(
            health.ok,
            "a young running web task that saturates the lane must stay HEALTHY: {:?}",
            health.reason
        );
        assert_eq!(health.status, "ok");

        // --- Case 2: the same task wedged past its budget (started_at in the deep past). ---
        let wedged_started = (Utc::now() - chrono::Duration::seconds((budget + 120) as i64))
            .to_rfc3339_opts(SecondsFormat::Secs, true);
        state
            .registry
            .force_started_at_for_test(&busy.id, &wedged_started)
            .expect("backdate started_at");
        let health = compute_dispatch_health(&state);
        assert!(
            !health.ok,
            "a web task Running past chatgpt_max_wait_minutes + grace must be DEGRADED"
        );
        assert_eq!(health.status, "degraded");
        let reason = health.reason.unwrap_or_default();
        assert!(reason.contains("wedged past its budget"), "got: {reason}");
        // The new gauge value must also reflect the over-budget age.
        let age = health
            .info
            .oldest_running_web_age_seconds
            .expect("running age computed");
        assert!(
            age > budget,
            "oldest_running_web_age_seconds should exceed budget, got {age}"
        );
    }

    /// A panic that happens AFTER a legitimate terminal transition must NOT
    /// override the existing terminal state (Done -> Error is illegal) and must
    /// not leak the permit. We model the "already terminal" precondition by
    /// marking the task Done first, then driving the panic observer's marking
    /// path directly via the registry (mirroring spawn_session's tolerance of
    /// RegistryError::InvalidTransition).
    #[tokio::test]
    async fn panic_after_terminal_does_not_override_state() {
        let state = AppState::bootstrap(test_config_with_token(None)).expect("bootstrap");
        let session = state
            .registry
            .create_session(NewSession {
                provider: ProviderKind::Nvidia,
                model_alias: None,
                prompt: "already done".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .expect("create session");
        // Reach a legitimate terminal state first.
        state.registry.mark_running(&session.id).expect("running");
        state
            .registry
            .mark_done(&session.id, Some("m".to_string()), "ok".to_string(), None)
            .expect("done");

        // The panic observer would call mark_error("panic", ..). Done -> Error is
        // illegal, so it must return InvalidTransition and the state stays Done.
        let result = state
            .registry
            .mark_error(&session.id, "panic", "task panicked".to_string());
        assert!(
            matches!(result, Err(RegistryError::InvalidTransition { .. })),
            "Done -> Error(panic) must be an illegal transition the observer tolerates"
        );
        let record = state.registry.get(&session.id).expect("present");
        assert_eq!(
            record.state,
            SessionState::Done,
            "existing terminal state must be preserved, not overridden by panic"
        );
    }

    // ---- S6 workflow-driver tests ------------------------------------------

    /// Build an enforce-mode config and PRE-CREATE the workflow on disk so the bootstrap
    /// registry resolves it by id (the daemon never mints a Draft itself).
    fn enforce_config_with_workflow(
        workflow_id: &str,
        plan_revision: &str,
        baseline_commit: &str,
        total_stages: u32,
    ) -> AppConfig {
        let mut config = test_config_with_token(Some("op"));
        let wf_dir = unique_test_path("workflow");
        {
            let store = Arc::new(WorkflowStore::open(wf_dir.clone()).expect("open workflow store"));
            WorkflowMachine::open_or_create(
                store,
                workflow_id,
                plan_revision,
                baseline_commit,
                total_stages,
            )
            .expect("create workflow");
        }
        config.workflow.enforce = true;
        config.workflow.dir = wf_dir;
        config
    }

    /// Resolve the shared workflow machine for `workflow_id` via the registry. This is the
    /// SAME cached `Arc` the lease verifier and the accept boundary use, so a test that
    /// mutates it observes (and is observed by) the production paths.
    fn test_machine(state: &AppState, workflow_id: &str) -> Arc<WorkflowMachine> {
        state
            .workflow_registry
            .as_ref()
            .expect("enforce mode holds a registry")
            .get_existing(workflow_id)
            .expect("workflow store ok")
            .expect("workflow exists")
    }

    /// Wrap a `WorkflowCommand` into the operator `advance` body.
    fn advance_req(workflow_id: Option<&str>, command: WorkflowCommand) -> AdvanceRequest {
        AdvanceRequest {
            workflow_id: workflow_id.map(|s| s.to_string()),
            command,
        }
    }

    /// Create a terminal-Done registry task with `id` (the terminal-Done evidence a task-bound
    /// verdict — plan-review / stage-review / overview — now requires, Phase 0c items 1 & 3).
    fn done_task(state: &AppState, id: &str) {
        state
            .registry
            .create_session_with_id(
                id.to_string(),
                NewSession {
                    provider: ProviderKind::Nvidia,
                    model_alias: None,
                    prompt: "verdict evidence task".to_string(),
                    attachments: vec![],
                    one_shot: true,
                    expects_followup: false,
                    parent_task_id: None,
                },
            )
            .unwrap();
        state.registry.mark_running(id).unwrap();
        state
            .registry
            .mark_done(id, None, String::new(), None)
            .unwrap();
    }

    fn implement_lease_for(
        signing_key: &Arc<[u8]>,
        workflow_id: &str,
        plan_revision: &str,
        baseline_commit: &str,
        stage_id: u32,
        attempt_id: u32,
        task_id: &str,
    ) -> String {
        TestLeaseIssuer::new(signing_key.clone()).issue(
            LeaseRequest {
                workflow_id: workflow_id.into(),
                approval_epoch: 0,
                plan_revision: plan_revision.into(),
                baseline_commit: baseline_commit.into(),
                transition: LeaseTransition::Implement {
                    stage_id,
                    attempt_id,
                    expected_parent: baseline_commit.into(),
                    task_id: task_id.into(),
                    required_receipts: vec![],
                },
            },
            Duration::from_secs(300),
        )
    }

    fn plan_review_lease_for(
        signing_key: &Arc<[u8]>,
        workflow_id: &str,
        plan_revision: &str,
        baseline_commit: &str,
        task_id: &str,
    ) -> String {
        TestLeaseIssuer::new(signing_key.clone()).issue(
            LeaseRequest {
                workflow_id: workflow_id.into(),
                approval_epoch: 0,
                plan_revision: plan_revision.into(),
                baseline_commit: baseline_commit.into(),
                transition: LeaseTransition::PlanReview {
                    task_id: task_id.into(),
                },
            },
            Duration::from_secs(300),
        )
    }

    #[allow(clippy::too_many_arguments)] // test-only lease builder; mirrors LeaseTransition::Review fields
    fn stage_review_lease_for(
        signing_key: &Arc<[u8]>,
        workflow_id: &str,
        plan_revision: &str,
        baseline_commit: &str,
        stage_id: u32,
        impl_task_id: &str,
        result_commit: &str,
        review_task_id: &str,
    ) -> String {
        TestLeaseIssuer::new(signing_key.clone()).issue(
            LeaseRequest {
                workflow_id: workflow_id.into(),
                approval_epoch: 0,
                plan_revision: plan_revision.into(),
                baseline_commit: baseline_commit.into(),
                transition: LeaseTransition::Review {
                    stage_id,
                    impl_task_id: impl_task_id.into(),
                    result_commit: result_commit.into(),
                    task_id: review_task_id.into(),
                },
            },
            Duration::from_secs(300),
        )
    }

    /// The D44 blocker, resolved: with enforcement ON, an implement lease is rejected while
    /// the workflow sits at `Draft`, and the operator-authenticated DRIVER advances the SAME
    /// machine the daemon's lease verifier reads, so the very same kind of lease is then
    /// accepted at `StageReady`. Without the driver the workflow would be stuck at `Draft`
    /// and every implement would be rejected (which is why the flip was unsafe before).
    #[tokio::test]
    async fn enforce_driver_advances_machine_so_implement_lease_is_accepted_only_at_stage_ready() {
        let config = enforce_config_with_workflow("wf-e2e", "planrev-e2e", "basecommit0", 1);
        let state = AppState::bootstrap(config).expect("bootstrap enforce state");
        assert!(
            state.workflow_registry.is_some(),
            "enforce mode must hold a live workflow registry"
        );

        let intent: crate::lease::Intent = Some("implement".to_string());

        // At Draft: rejected.
        let lease_draft = implement_lease_for(
            &state.signing_key,
            "wf-e2e",
            "planrev-e2e",
            "basecommit0",
            1,
            1,
            "task-impl",
        );
        assert!(
            state
                .lease_verifier
                .verify(&lease_draft, &intent, unix_now())
                .is_err(),
            "implement lease must be rejected while the workflow is at Draft"
        );

        // Drive Draft -> StageReady{1} through the operator endpoints. The plan-review and pre-exec
        // overview verdicts are task-bound (terminal-Done evidence + the reserved run), so begin a
        // plan review and an overview on the machine (emulating the accept boundary), then record
        // each verdict against its Done registry task. HumanApproval is unchanged.
        let driver_machine = test_machine(&state, "wf-e2e");
        driver_machine.begin_plan_review("pr-e2e").unwrap();
        done_task(&state, "pr-e2e");
        done_task(&state, "ov-e2e");
        // Plan-review verdict -> PlanReviewShip.
        let _ = advance_workflow(
            State(state.clone()),
            Json(advance_req(
                Some("wf-e2e"),
                WorkflowCommand::PlanReview {
                    task_id: Some("pr-e2e".into()),
                    verdict: Verdict::Ship,
                    source: "test".into(),
                },
            )),
        )
        .await
        .expect("plan-review verdict");
        // Begin the pre-exec overview run (the accept boundary sets pending_overview), then record
        // its verdict bound to that reserved task.
        driver_machine
            .begin_overview(
                crate::lease::OverviewPhase::PreExec,
                "ov-e2e",
                "wf-e2e",
                0,
                "planrev-e2e",
                "basecommit0",
            )
            .unwrap();
        for cmd in [
            WorkflowCommand::PreexecOverview {
                task_id: Some("ov-e2e".into()),
                verdict: Verdict::Ship,
                source: "test".into(),
            },
            WorkflowCommand::HumanApproval {
                source: "test".into(),
            },
        ] {
            let _ = advance_workflow(State(state.clone()), Json(advance_req(Some("wf-e2e"), cmd)))
                .await
                .expect("advance transition");
        }
        let status = workflow_status(
            State(state.clone()),
            Query(WorkflowStatusQuery {
                workflow_id: Some("wf-e2e".to_string()),
            }),
        )
        .await
        .expect("status after drive");
        assert_eq!(
            status.0.record.phase,
            crate::workflow::Phase::StageReady { stage_id: 1 },
            "driver must advance the workflow to StageReady"
        );

        // At StageReady: the SAME verifier the daemon uses now accepts the implement lease.
        let lease_ready = implement_lease_for(
            &state.signing_key,
            "wf-e2e",
            "planrev-e2e",
            "basecommit0",
            1,
            1,
            "task-impl",
        );
        state
            .lease_verifier
            .verify(&lease_ready, &intent, unix_now())
            .expect("implement lease must be accepted at StageReady");
    }

    /// On the default cooperative path (`workflow.enforce = false`) there is no live machine,
    /// so the driver endpoints fail closed with 503 instead of silently accepting commands.
    #[tokio::test]
    async fn workflow_endpoints_return_503_when_enforcement_is_off() {
        let state =
            AppState::bootstrap(test_config_with_token(Some("op"))).expect("bootstrap default");
        assert!(
            state.workflow_registry.is_none(),
            "default path must not hold a workflow registry"
        );
        let status = workflow_status(
            State(state.clone()),
            Query(WorkflowStatusQuery { workflow_id: None }),
        )
        .await;
        assert!(
            matches!(status, Err(ref e) if e.status == StatusCode::SERVICE_UNAVAILABLE),
            "status must be 503 when enforcement is off"
        );
        let advance = advance_workflow(
            State(state.clone()),
            Json(advance_req(
                None,
                WorkflowCommand::PlanReview {
                    task_id: None,
                    verdict: Verdict::Ship,
                    source: "x".into(),
                },
            )),
        )
        .await;
        assert!(
            matches!(advance, Err(ref e) if e.status == StatusCode::SERVICE_UNAVAILABLE),
            "advance must be 503 when enforcement is off"
        );
    }

    #[tokio::test]
    async fn plan_review_submit_rejects_workflow_options() {
        let config = enforce_config_with_workflow("wf-plan", "plan-plan", "base-plan", 1);
        let state = AppState::bootstrap(config).expect("bootstrap enforce state");
        let machine = test_machine(&state, "wf-plan");
        let lease_a = plan_review_lease_for(
            &state.signing_key,
            "wf-plan",
            "plan-plan",
            "base-plan",
            "pr-a",
        );
        let mut headers_a = HeaderMap::new();
        headers_a.insert(
            wire::HEADER_WORKFLOW_LEASE,
            axum::http::HeaderValue::from_str(&lease_a).unwrap(),
        );
        let first = submit_task(
            State(state.clone()),
            headers_a,
            Json(SubmitTaskRequest {
                provider: ProviderKind::Nvidia,
                model: None,
                client_turn_id: None,
                prompt: "review this plan".to_string(),
                attachments: vec![],
                intent: Some("review".to_string()),
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
                workflow_task_id: Some("pr-a".to_string()),
                auto_workflow: None,
                required_app: None,
            }),
        )
        .await;
        assert!(
            matches!(first, Err(ref e) if e.status == StatusCode::BAD_REQUEST),
            "review must reject workflow-specific options"
        );
        assert_eq!(machine.snapshot().phase, crate::workflow::Phase::Draft);
    }

    #[tokio::test]
    async fn enforced_implement_auto_workflow_can_be_enabled_or_disabled_per_request() {
        let config = enforce_config_with_workflow("wf-auto-seed", "plan-auto", "base-auto", 1);
        let state = AppState::bootstrap(config).expect("bootstrap enforce state");

        let disabled = submit_task(
            State(state.clone()),
            HeaderMap::new(),
            Json(SubmitTaskRequest {
                provider: ProviderKind::Nvidia,
                model: None,
                client_turn_id: None,
                prompt: "implement with explicit opt-out".to_string(),
                attachments: vec![],
                intent: Some("implement".to_string()),
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
                workflow_task_id: None,
                auto_workflow: Some(false),
                required_app: None,
            }),
        )
        .await;
        assert!(matches!(disabled, Err(ref error) if error.status == StatusCode::FORBIDDEN));

        let accepted = submit_task(
            State(state.clone()),
            HeaderMap::new(),
            Json(SubmitTaskRequest {
                provider: ProviderKind::Nvidia,
                model: None,
                client_turn_id: None,
                prompt: "implement with automatic workflow".to_string(),
                attachments: vec![],
                intent: Some("implement".to_string()),
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
                workflow_task_id: None,
                auto_workflow: None,
                required_app: None,
            }),
        )
        .await;
        assert!(accepted.is_ok());
        let records = state
            .workflow_registry
            .as_ref()
            .expect("workflow registry")
            .list()
            .expect("list workflows");
        assert!(records
            .iter()
            .any(|record| record.workflow_id.starts_with(AUTO_WORKFLOW_PREFIX)));
    }

    #[tokio::test]
    async fn plan_review_submit_rolls_back_when_bound_session_insert_fails() {
        let config = enforce_config_with_workflow("wf-pr-dupe", "plan-pr-dupe", "base-pr-dupe", 1);
        let state = AppState::bootstrap(config).expect("bootstrap enforce state");
        let machine = test_machine(&state, "wf-pr-dupe");
        state
            .registry
            .create_session_with_id(
                "pr-dupe".to_string(),
                NewSession {
                    provider: ProviderKind::Nvidia,
                    model_alias: None,
                    prompt: "pre-existing row".to_string(),
                    attachments: vec![],
                    one_shot: true,
                    expects_followup: false,
                    parent_task_id: None,
                },
            )
            .unwrap();
        let lease = plan_review_lease_for(
            &state.signing_key,
            "wf-pr-dupe",
            "plan-pr-dupe",
            "base-pr-dupe",
            "pr-dupe",
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            wire::HEADER_WORKFLOW_LEASE,
            axum::http::HeaderValue::from_str(&lease).unwrap(),
        );
        let result = submit_task(
            State(state.clone()),
            headers,
            Json(SubmitTaskRequest {
                provider: ProviderKind::Nvidia,
                model: None,
                client_turn_id: None,
                prompt: "x".to_string(),
                attachments: vec![],
                intent: Some("review".to_string()),
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
                workflow_task_id: Some("pr-dupe".to_string()),
                auto_workflow: None,
                required_app: None,
            }),
        )
        .await;
        assert!(
            result.is_err(),
            "duplicate explicit registry id must reject"
        );
        assert_eq!(
            machine.snapshot().phase,
            crate::workflow::Phase::Draft,
            "registry create failure after plan-review accept must roll back"
        );
    }

    #[tokio::test]
    async fn workflow_status_reports_missing_inflight_task_as_degraded() {
        let config =
            enforce_config_with_workflow("wf-degraded", "plan-degraded", "base-degraded", 1);
        let state = AppState::bootstrap(config).expect("bootstrap enforce state");
        let machine = test_machine(&state, "wf-degraded");
        machine.begin_plan_review("missing-review-task").unwrap();
        let status = workflow_status(
            State(state.clone()),
            Query(WorkflowStatusQuery {
                workflow_id: Some("wf-degraded".to_string()),
            }),
        )
        .await
        .expect("workflow status");
        let reason = status
            .0
            .degraded_reason
            .clone()
            .expect("a missing in-flight task must report a degraded reason");
        // Phase 0e (item 3): the reason categorizes the condition but MUST NOT leak the raw
        // in-flight task_id (a free-form id). The structured record.phase still carries it.
        assert!(
            !reason.contains("missing-review-task"),
            "degraded reason must not leak the raw task id: {reason}"
        );
        assert!(
            reason.contains("plan_review") && reason.contains("missing from registry"),
            "degraded reason should categorize the condition: {reason}"
        );
    }

    #[tokio::test]
    async fn workflow_degraded_reason_redacts_task_id_and_provider_error_message() {
        // Phase 0e (item 3): a terminal-error in-flight task degrades the workflow, but the operator
        // `degraded_reason` must REDACT the raw task_id AND the registry error_message (which can
        // carry filesystem paths / raw provider error text). It surfaces only the phase category and
        // the short, stable error_kind classifier.
        let config = enforce_config_with_workflow("wf-leak", "plan-leak", "base-leak", 1);
        let state = AppState::bootstrap(config).expect("bootstrap enforce state");
        let machine = test_machine(&state, "wf-leak");

        // Create an in-flight plan-review task and drive it to a terminal error carrying a sensitive
        // path + provider-error string in the error_message.
        let task_id = "plan-leak-task-SECRETID";
        machine.begin_plan_review(task_id).unwrap();
        state
            .registry
            .create_session_with_id(
                task_id.to_string(),
                NewSession {
                    provider: ProviderKind::Chatgpt,
                    model_alias: None,
                    prompt: "plan review".to_string(),
                    attachments: vec![],
                    one_shot: true,
                    expects_followup: false,
                    parent_task_id: None,
                },
            )
            .unwrap();
        state.registry.mark_running(task_id).unwrap();
        let sensitive_message =
            "open /Users/secret/path/.webai-dispatch/runs/leak/reply.md failed: provider boom";
        state
            .registry
            .mark_error(task_id, "chatgpt-error", sensitive_message.to_string())
            .unwrap();

        let status = workflow_status(
            State(state.clone()),
            Query(WorkflowStatusQuery {
                workflow_id: Some("wf-leak".to_string()),
            }),
        )
        .await
        .expect("workflow status");
        let reason = status
            .0
            .degraded_reason
            .clone()
            .expect("a terminal-error in-flight task must report a degraded reason");

        // No raw task id, no raw error_message / embedded path / provider text.
        assert!(
            !reason.contains(task_id),
            "degraded reason must not leak the raw task id: {reason}"
        );
        assert!(
            !reason.contains("/Users/secret/path") && !reason.contains("provider boom"),
            "degraded reason must not leak the raw provider error / path: {reason}"
        );
        // It still tells the operator the phase category, the terminal-error condition, and the
        // bounded, stable error_kind classifier.
        assert!(
            reason.contains("plan_review") && reason.contains("terminal error"),
            "degraded reason should categorize the condition: {reason}"
        );
        assert!(
            reason.contains("chatgpt-error"),
            "degraded reason should surface the stable error_kind classifier: {reason}"
        );
    }

    #[test]
    fn decide_workflow_reconcile_abandons_error_and_missing_but_leaves_live_or_done() {
        // Pure decision (Phase 1 / Pro #4): a terminal-error or missing in-flight task means the
        // workflow can never receive a verdict -> abandon. A still-running task, or a terminal-success
        // task whose verdict is merely pending, is LEFT alone.
        assert!(
            decide_workflow_reconcile("plan_review", None, None).is_some(),
            "missing task -> abandon"
        );
        assert!(
            decide_workflow_reconcile(
                "stage_impl",
                Some(SessionState::Error),
                Some(TaskOutcome::Error),
            )
            .is_some(),
            "terminal-error task -> abandon"
        );
        for state in [
            SessionState::Queued,
            SessionState::Running,
            SessionState::Done,
            SessionState::Confirmed,
            SessionState::Reaped,
        ] {
            assert!(
                decide_workflow_reconcile("stage_review", Some(state), Some(TaskOutcome::Success),)
                    .is_none(),
                "{state:?} must be left alone (not abandoned)"
            );
        }
        assert!(
            decide_workflow_reconcile(
                "stage_review",
                Some(SessionState::Confirmed),
                Some(TaskOutcome::Error),
            )
            .is_some(),
            "a confirmed error is not terminal success"
        );
    }

    #[test]
    fn reconcile_workflows_abandons_a_workflow_wedged_on_a_terminal_error_task() {
        // A plan-review task that reached terminal error leaves the workflow stuck in
        // plan_review_running forever (no verdict can arrive). reconcile_workflows must auto-abandon it
        // back to Draft — the runtime/startup analog of session crash-recovery.
        let config = enforce_config_with_workflow("wf-rec", "plan-rec", "base-rec", 1);
        let state = AppState::bootstrap(config).expect("bootstrap enforce state");
        let machine = test_machine(&state, "wf-rec");
        let task_id = "plan-rec-task";
        machine.begin_plan_review(task_id).unwrap();
        state
            .registry
            .create_session_with_id(
                task_id.to_string(),
                NewSession {
                    provider: ProviderKind::Chatgpt,
                    model_alias: None,
                    prompt: "plan review".to_string(),
                    attachments: vec![],
                    one_shot: true,
                    expects_followup: false,
                    parent_task_id: None,
                },
            )
            .unwrap();
        state.registry.mark_running(task_id).unwrap();
        state
            .registry
            .mark_error(task_id, "chatgpt-error", "boom".to_string())
            .unwrap();
        assert!(
            matches!(
                machine.snapshot().phase,
                crate::workflow::Phase::PlanReviewRunning { .. }
            ),
            "precondition: workflow is wedged in plan_review_running"
        );

        let abandoned = state.reconcile_workflows();
        assert_eq!(abandoned, 1, "the wedged workflow must be auto-abandoned");
        assert_eq!(
            machine.snapshot().phase,
            crate::workflow::Phase::Draft,
            "an abandoned plan-review returns to Draft for re-review"
        );
        assert_eq!(
            state.reconcile_workflows(),
            0,
            "reconcile is idempotent — a recovered workflow is left alone"
        );
    }

    #[test]
    fn reconcile_workflows_leaves_a_healthy_running_task_alone() {
        // A workflow whose in-flight task is still Running must NOT be abandoned.
        let config = enforce_config_with_workflow("wf-live", "plan-live", "base-live", 1);
        let state = AppState::bootstrap(config).expect("bootstrap enforce state");
        let machine = test_machine(&state, "wf-live");
        let task_id = "plan-live-task";
        machine.begin_plan_review(task_id).unwrap();
        state
            .registry
            .create_session_with_id(
                task_id.to_string(),
                NewSession {
                    provider: ProviderKind::Chatgpt,
                    model_alias: None,
                    prompt: "plan review".to_string(),
                    attachments: vec![],
                    one_shot: true,
                    expects_followup: false,
                    parent_task_id: None,
                },
            )
            .unwrap();
        state.registry.mark_running(task_id).unwrap();

        assert_eq!(
            state.reconcile_workflows(),
            0,
            "a healthy running in-flight task must be left alone"
        );
        assert!(
            matches!(
                machine.snapshot().phase,
                crate::workflow::Phase::PlanReviewRunning { .. }
            ),
            "the workflow stays in plan_review_running while its task runs"
        );
    }

    #[test]
    fn abandon_in_flight_if_task_is_a_noop_on_a_stale_task_id() {
        // Phase 1B review BLOCKER (the stale-snapshot race): a reconcile pass that snapshotted task
        // T1 must NOT clobber a NEWER in-flight task T2. abandon_in_flight_if_task abandons only when
        // the CURRENT phase still names the expected task id.
        let config = enforce_config_with_workflow("wf-race", "plan-race", "base-race", 1);
        let state = AppState::bootstrap(config).expect("bootstrap enforce state");
        let machine = test_machine(&state, "wf-race");
        machine.begin_plan_review("T1").unwrap();
        machine.abandon_in_flight("recover T1").unwrap(); // back to Draft
        machine.begin_plan_review("T2").unwrap(); // a NEW in-flight task T2

        let abandoned_stale = machine.abandon_in_flight_if_task("T1", "stale T1").unwrap();
        assert!(!abandoned_stale, "a stale T1 abandon must be a no-op");
        match machine.snapshot().phase {
            crate::workflow::Phase::PlanReviewRunning { task_id, .. } => {
                assert_eq!(
                    task_id.as_str(),
                    "T2",
                    "the newer in-flight task T2 must be untouched"
                );
            }
            other => panic!("expected PlanReviewRunning(T2), got {other:?}"),
        }

        let abandoned_fresh = machine.abandon_in_flight_if_task("T2", "fresh T2").unwrap();
        assert!(abandoned_fresh, "abandoning the CURRENT task must succeed");
        assert_eq!(machine.snapshot().phase, crate::workflow::Phase::Draft);
    }

    #[test]
    fn reconcile_workflows_abandons_a_workflow_with_a_missing_task_row() {
        // An in-flight task whose registry row never existed (NotFound) → the workflow can't get a
        // verdict → abandon. (A transient non-NotFound lookup error would instead skip — see code.)
        let config = enforce_config_with_workflow("wf-ghost", "plan-ghost", "base-ghost", 1);
        let state = AppState::bootstrap(config).expect("bootstrap enforce state");
        let machine = test_machine(&state, "wf-ghost");
        machine.begin_plan_review("ghost-task").unwrap(); // no registry session ever created
        assert_eq!(
            state.reconcile_workflows(),
            1,
            "a workflow whose in-flight task row is missing must be abandoned"
        );
        assert_eq!(machine.snapshot().phase, crate::workflow::Phase::Draft);
    }

    #[test]
    fn reconcile_workflows_leaves_a_terminal_done_task_alone() {
        // A Done in-flight task is terminal-SUCCESS with its verdict merely pending — reconcile must
        // NOT abandon it (the verdict path still records it).
        let config = enforce_config_with_workflow("wf-done", "plan-done", "base-done", 1);
        let state = AppState::bootstrap(config).expect("bootstrap enforce state");
        let machine = test_machine(&state, "wf-done");
        let task_id = "plan-done-task";
        machine.begin_plan_review(task_id).unwrap();
        state
            .registry
            .create_session_with_id(
                task_id.to_string(),
                NewSession {
                    provider: ProviderKind::Chatgpt,
                    model_alias: None,
                    prompt: "plan review".to_string(),
                    attachments: vec![],
                    one_shot: true,
                    expects_followup: false,
                    parent_task_id: None,
                },
            )
            .unwrap();
        state.registry.mark_running(task_id).unwrap();
        state
            .registry
            .mark_done(task_id, None, "verdict text".to_string(), None)
            .unwrap();
        assert_eq!(
            state.reconcile_workflows(),
            0,
            "a terminal-Done task (verdict pending) must be left alone, not abandoned"
        );
        assert!(matches!(
            machine.snapshot().phase,
            crate::workflow::Phase::PlanReviewRunning { .. }
        ));
    }

    #[tokio::test]
    async fn verified_plan_review_lease_for_a_cannot_mutate_workflow_b() {
        // ISOLATION: a lease verified for workflow A names A in its claims; if the accept
        // boundary is (mis)pointed at workflow B's machine, the per-machine binding check
        // rejects it as a conflict and B is left untouched. In production the accept boundary
        // resolves the machine BY claims.workflow_id (so an A-lease can only ever reach A);
        // this is the backstop proving a cross-workflow mutation cannot happen.
        let config = enforce_config_with_workflow("wf-stale-a", "plan-stale-a", "base-stale-a", 1);
        let state = AppState::bootstrap(config).expect("bootstrap enforce state");
        let machine_a = test_machine(&state, "wf-stale-a");
        // Activate a SECOND, independent workflow B (concurrent workflows are allowed).
        let machine_b = state
            .workflow_registry
            .as_ref()
            .expect("enforce mode holds a registry")
            .activate("wf-stale-b", "plan-stale-b", "base-stale-b", 1)
            .expect("activate workflow B");
        let lease = plan_review_lease_for(
            &state.signing_key,
            "wf-stale-a",
            "plan-stale-a",
            "base-stale-a",
            "pr-stale",
        );
        let verified = state
            .lease_verifier
            .verify(&lease, &Some("review".to_string()), unix_now())
            .expect("lease verifies against workflow A");
        let request = SubmitTaskRequest {
            provider: ProviderKind::Nvidia,
            model: None,
            client_turn_id: None,
            prompt: "review".to_string(),
            attachments: vec![],
            intent: Some("review".to_string()),
            one_shot: true,
            expects_followup: false,
            parent_task_id: None,
            workflow_task_id: Some("pr-stale".to_string()),
            auto_workflow: None,
            required_app: None,
        };
        let accepted = accept_workflow_transition(&machine_b, &verified, &request);
        assert!(
            matches!(accepted, Err(ref e) if e.status == StatusCode::CONFLICT),
            "an A-verified lease applied to workflow B must be rejected by the binding check"
        );
        // Neither workflow moved.
        assert_eq!(machine_b.snapshot().phase, crate::workflow::Phase::Draft);
        assert_eq!(machine_a.snapshot().phase, crate::workflow::Phase::Draft);
    }

    #[tokio::test]
    async fn stage_review_submit_binds_review_task_id() {
        let (state, machine) = enforced_state_at_stage_ready_for_test(
            "wf-stage-review",
            "plan-stage-review",
            "base-stage-review",
        );
        machine
            .begin_stage_impl(
                1,
                "impl-stage-review",
                "base-stage-review",
                true,
                "plan-stage-review",
            )
            .unwrap();

        let lease_bad = stage_review_lease_for(
            &state.signing_key,
            "wf-stage-review",
            "plan-stage-review",
            "base-stage-review",
            1,
            "impl-stage-review",
            "commit-stage-review",
            "review-stage-review",
        );
        let mut headers_bad = HeaderMap::new();
        headers_bad.insert(
            wire::HEADER_WORKFLOW_LEASE,
            axum::http::HeaderValue::from_str(&lease_bad).unwrap(),
        );
        let rejected = submit_task(
            State(state.clone()),
            headers_bad,
            Json(SubmitTaskRequest {
                provider: ProviderKind::Nvidia,
                model: None,
                client_turn_id: None,
                prompt: "review the implementation".to_string(),
                attachments: vec![],
                intent: Some("review".to_string()),
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
                workflow_task_id: Some("wrong-review-task".to_string()),
                auto_workflow: None,
                required_app: None,
            }),
        )
        .await;
        assert!(
            matches!(rejected, Err(ref e) if e.status == StatusCode::BAD_REQUEST),
            "review must reject workflow-specific options"
        );
        assert!(matches!(
            machine.snapshot().phase,
            crate::workflow::Phase::StageImplRunning { ref task_id, .. }
                if task_id == "impl-stage-review"
        ));

        let accepted = submit_task(
            State(state.clone()),
            HeaderMap::new(),
            Json(SubmitTaskRequest {
                provider: ProviderKind::Nvidia,
                model: None,
                client_turn_id: None,
                prompt: "review the implementation".to_string(),
                attachments: vec![],
                intent: Some("review".to_string()),
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
                workflow_task_id: None,
                auto_workflow: None,
                required_app: None,
            }),
        )
        .await;
        assert!(
            accepted.is_ok(),
            "review without workflow options should be accepted"
        );
        assert!(matches!(
            machine.snapshot().phase,
            crate::workflow::Phase::StageImplRunning { ref task_id, .. }
                if task_id == "impl-stage-review"
        ));
    }

    /// Item 1 & 3: the operator verdict path is task-bound only. PlanReview / RecordStageReview /
    /// PreexecOverview / PostexecOverview with NO task_id are each a 400 (the taskless fallback is
    /// gone), and the workflow does not advance.
    #[tokio::test]
    async fn verdict_commands_require_a_task_id() {
        let config = enforce_config_with_workflow("wf-vt", "plan-vt", "base-vt", 1);
        let state = AppState::bootstrap(config).expect("bootstrap enforce state");
        let taskless = vec![
            WorkflowCommand::PlanReview {
                task_id: None,
                verdict: Verdict::Ship,
                source: "op".into(),
            },
            WorkflowCommand::RecordStageReview {
                task_id: None,
                verdict: Verdict::Ship,
            },
            WorkflowCommand::PreexecOverview {
                task_id: None,
                verdict: Verdict::Ship,
                source: "op".into(),
            },
            WorkflowCommand::PostexecOverview {
                task_id: None,
                verdict: Verdict::Ship,
                observed_plan_revision: "plan-vt".into(),
                source: "op".into(),
            },
        ];
        for cmd in taskless {
            let res =
                advance_workflow(State(state.clone()), Json(advance_req(Some("wf-vt"), cmd))).await;
            assert!(
                matches!(res, Err(ref e) if e.status == StatusCode::BAD_REQUEST),
                "a taskless verdict must be rejected as 400"
            );
        }
        assert_eq!(
            test_machine(&state, "wf-vt").snapshot().phase,
            crate::workflow::Phase::Draft,
            "rejected taskless verdicts must not advance the workflow"
        );
    }

    /// Item 3 (FIX-FIRST): an overview verdict must (a) name a terminal-Done task AND (b) name the
    /// SAME task the accept boundary reserved (`pending_overview`). Missing -> 404; non-terminal ->
    /// 409; a Done-but-UNRESERVED id -> 409 (pending mismatch, the BLOCKING-1 hole); only the
    /// correct reserved+Done task advances the gate and clears the marker.
    #[tokio::test]
    async fn overview_verdict_requires_the_reserved_terminal_done_task() {
        let config = enforce_config_with_workflow("wf-ovv", "plan-ovv", "base-ovv", 1);
        let state = AppState::bootstrap(config).expect("bootstrap enforce state");
        let machine = test_machine(&state, "wf-ovv");
        machine.record_plan_review(Verdict::Ship, "t").unwrap(); // -> PlanReviewShip
                                                                 // The accept boundary would have set this; emulate it directly for the verdict path.
        machine
            .begin_overview(
                crate::lease::OverviewPhase::PreExec,
                "done-ov",
                "wf-ovv",
                0,
                "plan-ovv",
                "base-ovv",
            )
            .unwrap();

        let overview_verdict = |task_id: &str| {
            advance_req(
                Some("wf-ovv"),
                WorkflowCommand::PreexecOverview {
                    task_id: Some(task_id.to_string()),
                    verdict: Verdict::Ship,
                    source: "op".into(),
                },
            )
        };

        // Missing task -> 404 (no terminal-Done evidence).
        let missing =
            advance_workflow(State(state.clone()), Json(overview_verdict("nope-ov"))).await;
        assert!(matches!(missing, Err(ref e) if e.status == StatusCode::NOT_FOUND));

        // Exists but not terminal Done (Queued) -> 409.
        state
            .registry
            .create_session_with_id(
                "queued-ov".to_string(),
                NewSession {
                    provider: ProviderKind::Nvidia,
                    model_alias: None,
                    prompt: "x".to_string(),
                    attachments: vec![],
                    one_shot: true,
                    expects_followup: false,
                    parent_task_id: None,
                },
            )
            .unwrap();
        let not_done =
            advance_workflow(State(state.clone()), Json(overview_verdict("queued-ov"))).await;
        assert!(matches!(not_done, Err(ref e) if e.status == StatusCode::CONFLICT));

        // Done but NOT the reserved overview task -> 409 (pending_overview mismatch). This is the
        // BLOCKING-1 hole: a random Done task must NOT be able to advance the overview gate.
        done_task(&state, "wrong-ov");
        let wrong =
            advance_workflow(State(state.clone()), Json(overview_verdict("wrong-ov"))).await;
        assert!(matches!(wrong, Err(ref e) if e.status == StatusCode::CONFLICT));
        assert_eq!(
            machine.snapshot().phase,
            crate::workflow::Phase::PlanReviewShip,
            "a rejected overview verdict must not advance the gate"
        );
        assert!(
            machine.snapshot().pending_overview.is_some(),
            "a rejected verdict must leave the pending overview marker intact"
        );

        // The reserved, terminal-Done task advances the gate and clears the marker.
        done_task(&state, "done-ov");
        let _ = advance_workflow(State(state.clone()), Json(overview_verdict("done-ov")))
            .await
            .expect("the reserved terminal-Done overview task advances the pre-exec gate");
        assert_eq!(
            machine.snapshot().phase,
            crate::workflow::Phase::PreexecOverviewShip
        );
        assert_eq!(machine.snapshot().pending_overview, None);
    }

    /// Item 3: the overview accept boundary binds the submitted workflow_task_id to the lease's
    /// overview task_id and durably reserves it (single-use overview run). A mismatch is forbidden;
    /// a second overview claiming the SAME id is a reservation conflict.
    #[tokio::test]
    async fn overview_accept_binds_and_reserves_the_task_id_once() {
        let config = enforce_config_with_workflow("wf-ova", "plan-ova", "base-ova", 1);
        let state = AppState::bootstrap(config).expect("bootstrap enforce state");
        let machine = test_machine(&state, "wf-ova");
        machine.record_plan_review(Verdict::Ship, "t").unwrap(); // -> PlanReviewShip

        let overview_lease = |task_id: &str| {
            TestLeaseIssuer::new(state.signing_key.clone()).issue(
                LeaseRequest {
                    workflow_id: "wf-ova".into(),
                    approval_epoch: 0,
                    plan_revision: "plan-ova".into(),
                    baseline_commit: "base-ova".into(),
                    transition: LeaseTransition::Overview {
                        phase: crate::lease::OverviewPhase::PreExec,
                        commit: "base-ova".into(),
                        task_id: task_id.into(),
                    },
                },
                Duration::from_secs(300),
            )
        };
        let request = |task_id: Option<&str>| SubmitTaskRequest {
            provider: ProviderKind::Nvidia,
            model: None,
            client_turn_id: None,
            prompt: "overview".to_string(),
            attachments: vec![],
            intent: Some("overview".to_string()),
            one_shot: true,
            expects_followup: false,
            parent_task_id: None,
            workflow_task_id: task_id.map(|s| s.to_string()),
            auto_workflow: None,
            required_app: None,
        };

        // Mismatched workflow_task_id -> forbidden.
        let v_mismatch = state
            .lease_verifier
            .verify(
                &overview_lease("ov-1"),
                &Some("overview".to_string()),
                unix_now(),
            )
            .expect("overview lease verifies at PlanReviewShip");
        let mismatch =
            accept_workflow_transition(&machine, &v_mismatch, &request(Some("wrong-id")));
        assert!(matches!(mismatch, Err(ref e) if e.status == StatusCode::FORBIDDEN));

        // Matching id -> Ok(Some(task_id)) and the id is reserved.
        let v_ok = state
            .lease_verifier
            .verify(
                &overview_lease("ov-1"),
                &Some("overview".to_string()),
                unix_now(),
            )
            .expect("overview lease verifies");
        let accepted = accept_workflow_transition(&machine, &v_ok, &request(Some("ov-1")))
            .expect("matching overview accept");
        assert_eq!(accepted, Some("ov-1".to_string()));

        // After the first accept, the single-active marker is set.
        assert!(machine.snapshot().pending_overview.is_some());

        // A second overview accept while one is pending is rejected (single-active, BLOCKING-1).
        // The lease still verifies (the phase is unchanged), but begin_overview rejects it.
        let v_dup = state
            .lease_verifier
            .verify(
                &overview_lease("ov-2"),
                &Some("overview".to_string()),
                unix_now(),
            )
            .expect("second overview lease verifies (phase unchanged)");
        let conflict = accept_workflow_transition(&machine, &v_dup, &request(Some("ov-2")));
        assert!(matches!(conflict, Err(ref e) if e.status == StatusCode::CONFLICT));
    }

    /// Phase 0c round-2 (FIX-FIRST, race fold): the overview accept reserves the task id BEFORE it
    /// publishes the `pending_overview` marker. If the id is ALREADY reserved (a stale or re-issued
    /// same-id lease), the accept fails reservation with a 409 and the marker is NEVER published —
    /// so a concurrent bound verdict reusing that id can never observe a marker and slip through.
    /// Proves reserve-before-marker: pre-reserve the id, then a matching overview accept conflicts
    /// AND leaves `pending_overview` unset.
    #[tokio::test]
    async fn overview_accept_reserves_the_task_id_before_publishing_the_pending_marker() {
        let config = enforce_config_with_workflow("wf-ovr", "plan-ovr", "base-ovr", 1);
        let state = AppState::bootstrap(config).expect("bootstrap enforce state");
        let machine = test_machine(&state, "wf-ovr");
        machine.record_plan_review(Verdict::Ship, "t").unwrap(); // -> PlanReviewShip

        let overview_lease = |task_id: &str| {
            TestLeaseIssuer::new(state.signing_key.clone()).issue(
                LeaseRequest {
                    workflow_id: "wf-ovr".into(),
                    approval_epoch: 0,
                    plan_revision: "plan-ovr".into(),
                    baseline_commit: "base-ovr".into(),
                    transition: LeaseTransition::Overview {
                        phase: crate::lease::OverviewPhase::PreExec,
                        commit: "base-ovr".into(),
                        task_id: task_id.into(),
                    },
                },
                Duration::from_secs(300),
            )
        };
        let request = |task_id: Option<&str>| SubmitTaskRequest {
            provider: ProviderKind::Nvidia,
            model: None,
            client_turn_id: None,
            prompt: "overview".to_string(),
            attachments: vec![],
            intent: Some("overview".to_string()),
            one_shot: true,
            expects_followup: false,
            parent_task_id: None,
            workflow_task_id: task_id.map(|s| s.to_string()),
            auto_workflow: None,
            required_app: None,
        };

        // Pre-reserve the overview task id, emulating a stale / re-issued same-id reservation that
        // already holds the slot before this accept runs.
        assert!(
            machine.reserve_task_id("dup-ov").unwrap(),
            "the first reservation of the id succeeds"
        );

        // A matching overview accept for the already-reserved id must fail with a 409 ...
        let v = state
            .lease_verifier
            .verify(
                &overview_lease("dup-ov"),
                &Some("overview".to_string()),
                unix_now(),
            )
            .expect("overview lease verifies at PlanReviewShip");
        let conflict = accept_workflow_transition(&machine, &v, &request(Some("dup-ov")));
        assert!(matches!(conflict, Err(ref e) if e.status == StatusCode::CONFLICT));

        // ... and the `pending_overview` marker must NEVER have been published, because reservation
        // is attempted (and here fails) before `begin_overview` sets the marker.
        assert!(
            machine.snapshot().pending_overview.is_none(),
            "the pending overview marker must not be published when reservation fails first"
        );
    }

    /// Item 5: the ForceResetToDraft operator command resets a STUCK idle non-terminal phase
    /// (PlanReviewShip here) to Draft, but refuses a completed (Done) workflow.
    #[tokio::test]
    async fn force_reset_to_draft_command_resets_a_stuck_phase_and_refuses_done() {
        let config = enforce_config_with_workflow("wf-fr", "plan-fr", "base-fr", 1);
        let state = AppState::bootstrap(config).expect("bootstrap enforce state");
        let machine = test_machine(&state, "wf-fr");
        machine.record_plan_review(Verdict::Ship, "t").unwrap(); // idle non-terminal: PlanReviewShip

        let reset = advance_workflow(
            State(state.clone()),
            Json(advance_req(
                Some("wf-fr"),
                WorkflowCommand::ForceResetToDraft {
                    reason: "operator unwedge".into(),
                },
            )),
        )
        .await
        .expect("force reset from an idle non-terminal phase");
        assert_eq!(reset.0.record.phase, crate::workflow::Phase::Draft);

        // Drive the workflow all the way to Done, then force-reset is refused (409).
        machine.record_plan_review(Verdict::Ship, "t").unwrap();
        machine.record_preexec_overview(Verdict::Ship, "t").unwrap();
        machine.record_human_approval("t").unwrap();
        machine
            .begin_stage_impl(1, "impl-fr", "base-fr", true, "plan-fr")
            .unwrap();
        machine
            .begin_stage_review(1, "impl-fr", "c1", "c1", true, "plan-fr", "rev-fr")
            .unwrap();
        machine.record_stage_review(Verdict::Ship).unwrap();
        machine
            .record_postexec_overview(Verdict::Ship, "plan-fr", "final")
            .unwrap();
        assert_eq!(machine.snapshot().phase, crate::workflow::Phase::Done);

        let refused = advance_workflow(
            State(state.clone()),
            Json(advance_req(
                Some("wf-fr"),
                WorkflowCommand::ForceResetToDraft {
                    reason: "cannot reset done".into(),
                },
            )),
        )
        .await;
        assert!(matches!(refused, Err(ref e) if e.status == StatusCode::CONFLICT));
        assert_eq!(machine.snapshot().phase, crate::workflow::Phase::Done);
    }

    #[test]
    fn advance_request_deserializes_activate_and_flattened_commands() {
        // The activate target id rides the TOP-LEVEL workflow_id (no collision with a flattened
        // variant field). Non-activate commands flatten with an optional top-level workflow_id.
        let activate: AdvanceRequest = serde_json::from_value(json!({
            "command": "activate",
            "workflow_id": "wf-x",
            "plan_revision": "p",
            "baseline": "b",
            "stages": 3,
        }))
        .expect("activate body parses");
        assert_eq!(activate.workflow_id.as_deref(), Some("wf-x"));
        assert!(matches!(
            activate.command,
            WorkflowCommand::Activate { stages: 3, .. }
        ));

        let targeted: AdvanceRequest = serde_json::from_value(json!({
            "workflow_id": "wf-y",
            "command": "plan_review",
            "verdict": "ship",
            "source": "op",
        }))
        .expect("targeted plan_review parses");
        assert_eq!(targeted.workflow_id.as_deref(), Some("wf-y"));
        assert!(matches!(
            targeted.command,
            WorkflowCommand::PlanReview { .. }
        ));

        // A command WITHOUT a top-level workflow_id defaults to None (resolved to the sole
        // workflow at the handler).
        let sole: AdvanceRequest = serde_json::from_value(json!({
            "command": "human_approval",
            "source": "op",
        }))
        .expect("sole-workflow command parses");
        assert!(sole.workflow_id.is_none());
        assert!(matches!(
            sole.command,
            WorkflowCommand::HumanApproval { .. }
        ));
    }

    #[tokio::test]
    async fn activate_creates_new_workflow_and_rejects_reactivating_an_in_flight_id() {
        let config = enforce_config_with_workflow("wf-old", "plan-old", "base-old", 1);
        let state = AppState::bootstrap(config).expect("bootstrap enforce state");
        // Activating a NEW id creates an independent workflow (wf-old is untouched and still
        // exists — concurrent per-id workflows are allowed).
        let activated = advance_workflow(
            State(state.clone()),
            Json(advance_req(
                Some("wf-new"),
                WorkflowCommand::Activate {
                    plan_revision: "plan-new".to_string(),
                    baseline: "base-new".to_string(),
                    stages: 2,
                },
            )),
        )
        .await
        .expect("activate a new workflow id");
        assert_eq!(activated.0.record.workflow_id, "wf-new");
        assert_eq!(activated.0.record.phase, crate::workflow::Phase::Draft);

        // Drive wf-new into an in-flight phase; RE-activating the SAME id is rejected (the
        // per-id Draft|Done guard never clobbers a mid-flight workflow).
        let machine = test_machine(&state, "wf-new");
        machine.begin_plan_review("pr-inflight").unwrap();
        let rejected = advance_workflow(
            State(state.clone()),
            Json(advance_req(
                Some("wf-new"),
                WorkflowCommand::Activate {
                    plan_revision: "plan-new2".to_string(),
                    baseline: "base-new2".to_string(),
                    stages: 1,
                },
            )),
        )
        .await;
        assert!(
            matches!(rejected, Err(ref e) if e.status == StatusCode::CONFLICT),
            "re-activating an in-flight workflow id must be rejected"
        );
        assert!(matches!(
            machine.snapshot().phase,
            crate::workflow::Phase::PlanReviewRunning { .. }
        ));

        // A DIFFERENT new id activates fine despite wf-new being in flight (the old global
        // cross-workflow block was intentionally removed).
        let other = advance_workflow(
            State(state.clone()),
            Json(advance_req(
                Some("wf-next"),
                WorkflowCommand::Activate {
                    plan_revision: "plan-next".to_string(),
                    baseline: "base-next".to_string(),
                    stages: 1,
                },
            )),
        )
        .await
        .expect("a different new workflow id is not blocked by another workflow's in-flight task");
        assert_eq!(other.0.record.workflow_id, "wf-next");
    }

    #[tokio::test]
    async fn activate_is_not_blocked_by_an_unrelated_active_registry_task() {
        // CONCURRENCY CHANGE: the old global "reject activate while any task is queued/running"
        // block was removed. Activating a NEW workflow id must succeed even when an unrelated
        // task is in flight, so independent agents can run concurrent workflows.
        let config = enforce_config_with_workflow(
            "wf-registry-old",
            "plan-registry-old",
            "base-registry-old",
            1,
        );
        let state = AppState::bootstrap(config).expect("bootstrap enforce state");
        state
            .registry
            .create_session(NewSession {
                provider: ProviderKind::Nvidia,
                model_alias: None,
                prompt: "queued unrelated task".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();

        let activated = advance_workflow(
            State(state.clone()),
            Json(advance_req(
                Some("wf-registry-next"),
                WorkflowCommand::Activate {
                    plan_revision: "plan-registry-next".to_string(),
                    baseline: "base-registry-next".to_string(),
                    stages: 1,
                },
            )),
        )
        .await
        .expect("activating a new workflow id is no longer blocked by an unrelated active task");
        assert_eq!(activated.0.record.workflow_id, "wf-registry-next");
        // The pre-existing workflow still resolves independently.
        assert_eq!(
            test_machine(&state, "wf-registry-old")
                .snapshot()
                .workflow_id,
            "wf-registry-old"
        );
    }

    // ---- S6 accept-boundary tests (review R1 folds, HTTP path) ---------------

    /// Spawn a live test server in ENFORCE mode with the workflow pre-driven to StageReady{1}
    /// (plan-review + preexec-overview + human-approval receipts present), so a real implement
    /// lease can be accepted through `POST /v1/tasks`.
    async fn spawn_enforced_server_at_stage_ready(
        workflow_id: &str,
        plan_revision: &str,
        baseline_commit: &str,
    ) -> TestServer {
        let config = enforce_config_with_workflow(workflow_id, plan_revision, baseline_commit, 1);
        let state = AppState::bootstrap(config).expect("bootstrap enforce state");
        let machine = test_machine(&state, workflow_id);
        machine.record_plan_review(Verdict::Ship, "t").unwrap();
        machine.record_preexec_overview(Verdict::Ship, "t").unwrap();
        machine.record_human_approval("t").unwrap();

        let service_token = state.service_token.to_string();
        let operator_token = state.operator_token.as_ref().map(|t| t.to_string());
        let signing_key = state.signing_key.clone();
        let registry = state.registry.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let addr = listener.local_addr().expect("listener addr");
        let app = build_router(state).into_make_service_with_connect_info::<SocketAddr>();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve test router");
        });
        let base_url = format!("http://{addr}");
        let probe = reqwest::Client::new();
        for _ in 0..100 {
            if probe
                .get(format!("{base_url}/healthz"))
                .send()
                .await
                .is_ok()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        TestServer {
            base_url,
            service_token,
            operator_token,
            signing_key,
            registry,
            handle,
        }
    }

    /// Review R1-f1: in enforce mode an implement submission is accepted ONLY when its declared
    /// `workflow_task_id` equals the lease's task_id, and the returned registry task IS that id.
    /// A mismatch (or omission) is rejected. Pre-fix, `/v1/tasks` discarded the verified lease
    /// and created an unrelated generated id, so any non-empty lease task_id was accepted.
    #[tokio::test]
    async fn enforced_submit_binds_implement_lease_to_the_returned_task_id() {
        let srv = spawn_enforced_server_at_stage_ready("wf-b", "plan-b", "base-b").await;
        // Two leases for the same stage/attempt/task_id (distinct single-use jtis). `verify`
        // consumes the jti before the workflow_task_id check, so the rejected attempt below uses
        // its own lease and the accepted attempt uses a fresh one.
        let lease_bad = implement_lease_for(
            &srv.signing_key,
            "wf-b",
            "plan-b",
            "base-b",
            1,
            1,
            "wf-task-1",
        );
        let lease_ok = implement_lease_for(
            &srv.signing_key,
            "wf-b",
            "plan-b",
            "base-b",
            1,
            1,
            "wf-task-1",
        );
        // Mismatched workflow_task_id -> rejected (and does NOT advance the workflow).
        let bad = post_submit(
            &srv,
            json!({"provider":"chatgpt","prompt":"x","intent":"implement","workflow_task_id":"not-the-lease-task"}),
            Some(&srv.service_token),
            Some(&lease_bad),
            None,
        )
        .await;
        assert_eq!(
            bad.status(),
            StatusCode::FORBIDDEN,
            "a workflow_task_id that does not match the lease must be rejected"
        );

        // Matching workflow_task_id -> accepted, and the returned task id IS the lease's.
        let ok = post_submit(
            &srv,
            json!({"provider":"chatgpt","prompt":"x","intent":"implement","workflow_task_id":"wf-task-1"}),
            Some(&srv.service_token),
            Some(&lease_ok),
            None,
        )
        .await;
        let status = ok.status();
        let body = ok.json::<serde_json::Value>().await.unwrap_or(json!({}));
        srv.handle.abort();
        assert_eq!(
            status,
            StatusCode::CREATED,
            "matching submission must be accepted"
        );
        assert_eq!(
            body["task_id"], "wf-task-1",
            "the accepted registry task id must be the lease's task id"
        );
    }

    /// Review R1-f2: only ONE implement can be accepted per stage/attempt. After the first
    /// accept advances the machine to StageImplRunning, a second (distinct) implement lease for
    /// the same stage/attempt is rejected. Pre-fix the machine stayed at StageReady, so both
    /// were accepted.
    #[tokio::test]
    async fn enforced_submit_accepts_only_one_implement_per_stage_attempt() {
        let srv = spawn_enforced_server_at_stage_ready("wf-c", "plan-c", "base-c").await;
        let lease_a =
            implement_lease_for(&srv.signing_key, "wf-c", "plan-c", "base-c", 1, 1, "task-a");
        let lease_b =
            implement_lease_for(&srv.signing_key, "wf-c", "plan-c", "base-c", 1, 1, "task-b");

        let first = post_submit(
            &srv,
            json!({"provider":"chatgpt","prompt":"x","intent":"implement","workflow_task_id":"task-a"}),
            Some(&srv.service_token),
            Some(&lease_a),
            None,
        )
        .await;
        assert_eq!(
            first.status(),
            StatusCode::CREATED,
            "first implement is accepted"
        );

        let second = post_submit(
            &srv,
            json!({"provider":"chatgpt","prompt":"x","intent":"implement","workflow_task_id":"task-b"}),
            Some(&srv.service_token),
            Some(&lease_b),
            None,
        )
        .await;
        srv.handle.abort();
        assert!(
            second.status().is_client_error(),
            "a second implement for the same stage/attempt must be rejected, got {}",
            second.status()
        );
    }

    /// Review R1 test-3: the workflow driver routes are operator-only at the ROUTER level (not
    /// just in direct handler calls). A service-token caller is rejected by the middleware
    /// (401); an operator-token caller reaches the handler. Phase 0c item 1 made the verdict path
    /// task-bound only, so a taskless plan_review is now a handler-level 400 (a different status
    /// than the middleware 401 — which still proves the operator token passed auth and reached the
    /// handler logic, the point of this route-level test).
    #[tokio::test]
    async fn workflow_advance_is_operator_only_at_route_level() {
        let srv = spawn_enforced_server_at_stage_ready("wf-d", "plan-d", "base-d").await;
        let body = json!({"command":"plan_review","verdict":"ship","source":"t"});
        let as_service = reqwest::Client::new()
            .post(format!("{}/v1/workflow/advance", srv.base_url))
            .bearer_auth(&srv.service_token)
            .json(&body)
            .send()
            .await
            .expect("advance as service");
        assert_eq!(
            as_service.status(),
            StatusCode::UNAUTHORIZED,
            "the service token must not reach the operator-only driver route"
        );
        let op = srv
            .operator_token
            .clone()
            .expect("operator token configured");
        let as_operator = reqwest::Client::new()
            .post(format!("{}/v1/workflow/advance", srv.base_url))
            .bearer_auth(op)
            .json(&body)
            .send()
            .await
            .expect("advance as operator");
        srv.handle.abort();
        assert_eq!(
            as_operator.status(),
            StatusCode::BAD_REQUEST,
            "the operator token must reach the handler (a taskless plan_review verdict is a 400, \
             not the middleware's 401)"
        );
    }

    // ---- S6 accept-boundary tests (review R2 folds, direct submit_task) ------

    /// Bootstrap an enforce-mode AppState with the workflow pre-driven to StageReady{1},
    /// returning the state + the shared machine for direct `submit_task` calls.
    fn enforced_state_at_stage_ready_for_test(
        workflow_id: &str,
        plan_revision: &str,
        baseline_commit: &str,
    ) -> (AppState, Arc<WorkflowMachine>) {
        let config = enforce_config_with_workflow(workflow_id, plan_revision, baseline_commit, 1);
        let state = AppState::bootstrap(config).expect("bootstrap enforce state");
        let machine = test_machine(&state, workflow_id);
        machine.record_plan_review(Verdict::Ship, "t").unwrap();
        machine.record_preexec_overview(Verdict::Ship, "t").unwrap();
        machine.record_human_approval("t").unwrap();
        (state, machine)
    }

    /// D8 honesty (item 1): the daemon CANNOT observe the caller's worktree. The bound stage-review
    /// accept boundary reflects the lease-bound `result_commit` as the observed HEAD and assumes a
    /// clean tree — it does NOT independently verify the caller's git state. This proves the
    /// COOPERATIVE-CLAIM semantics: an arbitrary `result_commit` (no real worktree/commit exists) is
    /// accepted purely on the lease binding and lands verbatim in `StageReviewRunning`.
    #[tokio::test]
    async fn stage_review_api_does_not_advance_workflow_under_d8() {
        let (state, machine) =
            enforced_state_at_stage_ready_for_test("wf-coop", "plan-coop", "base-coop");
        machine
            .begin_stage_impl(1, "impl-coop", "base-coop", true, "plan-coop")
            .unwrap();

        // A result_commit that is plainly not an observed git HEAD — there is no worktree at all. The
        // daemon accepts it because acceptance is a cooperative claim raised by the lease (not
        // daemon observation).
        let cooperative_commit = "cooperative-claim-not-daemon-observed";
        let lease = stage_review_lease_for(
            &state.signing_key,
            "wf-coop",
            "plan-coop",
            "base-coop",
            1,
            "impl-coop",
            cooperative_commit,
            "review-coop",
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            wire::HEADER_WORKFLOW_LEASE,
            axum::http::HeaderValue::from_str(&lease).unwrap(),
        );
        let accepted = submit_task(
            State(state.clone()),
            headers,
            Json(SubmitTaskRequest {
                provider: ProviderKind::Nvidia,
                model: None,
                client_turn_id: None,
                prompt: "review the implementation".to_string(),
                attachments: vec![],
                intent: Some("review".to_string()),
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
                workflow_task_id: Some("review-coop".to_string()),
                auto_workflow: None,
                required_app: None,
            }),
        )
        .await;
        assert!(
            matches!(accepted, Err(ref e) if e.status == StatusCode::BAD_REQUEST),
            "review API rejects workflow-specific options"
        );
        // Review is observational and leaves the implementation workflow untouched.
        match machine.snapshot().phase {
            crate::workflow::Phase::StageImplRunning { ref task_id, .. } => {
                assert_eq!(task_id, "impl-coop");
            }
            other => panic!("expected StageImplRunning, got {other:?}"),
        }
    }

    /// R2-1: in enforce mode a transition follow-up (parent_task_id + lease intent) is rejected
    /// BEFORE lease verification (so the lease is not burned) and does NOT advance the machine;
    /// the same lease then still works for the legal ROOT transition submit.
    #[tokio::test]
    async fn enforced_transition_followup_is_rejected_without_burning_the_lease() {
        let (state, machine) =
            enforced_state_at_stage_ready_for_test("wf-fu", "plan-fu", "base-fu");

        // A valid parent capability for some parent id (the rejection is before accept_followup,
        // so the parent need not be a fully-reusable tab; the capability MAC just has to verify).
        let parent_id = "task-parent-fu";
        let parent_cap =
            TaskCapability::mint(&state.signing_key, parent_id, Duration::from_secs(300));
        let lease = implement_lease_for(
            &state.signing_key,
            "wf-fu",
            "plan-fu",
            "base-fu",
            1,
            1,
            "wf-task-fu",
        );

        let mut follow_headers = HeaderMap::new();
        follow_headers.insert(
            wire::HEADER_TASK_CAPABILITY,
            axum::http::HeaderValue::from_str(&parent_cap).unwrap(),
        );
        follow_headers.insert(
            wire::HEADER_WORKFLOW_LEASE,
            axum::http::HeaderValue::from_str(&lease).unwrap(),
        );
        let follow_result = submit_task(
            State(state.clone()),
            follow_headers,
            Json(SubmitTaskRequest {
                provider: ProviderKind::Chatgpt,
                model: None,
                client_turn_id: None,
                prompt: "illicit transition follow-up".to_string(),
                attachments: vec![],
                intent: Some("implement".to_string()),
                one_shot: false,
                expects_followup: false,
                parent_task_id: Some(parent_id.to_string()),
                workflow_task_id: Some("wf-task-fu".to_string()),
                auto_workflow: None,
                required_app: None,
            }),
        )
        .await;
        assert!(
            matches!(follow_result, Err(ref e) if e.status == StatusCode::FORBIDDEN),
            "enforce-mode transition follow-ups must be rejected"
        );
        assert_eq!(
            machine.snapshot().phase,
            crate::workflow::Phase::StageReady { stage_id: 1 },
            "a rejected follow-up must not advance the workflow"
        );

        // The same lease must still be usable for the legal ROOT transition submit.
        let mut root_headers = HeaderMap::new();
        root_headers.insert(
            wire::HEADER_WORKFLOW_LEASE,
            axum::http::HeaderValue::from_str(&lease).unwrap(),
        );
        let root_result = submit_task(
            State(state.clone()),
            root_headers,
            Json(SubmitTaskRequest {
                provider: ProviderKind::Nvidia,
                model: None,
                client_turn_id: None,
                prompt: "legal root transition".to_string(),
                attachments: vec![],
                intent: Some("implement".to_string()),
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
                workflow_task_id: Some("wf-task-fu".to_string()),
                auto_workflow: None,
                required_app: None,
            }),
        )
        .await;
        assert!(
            root_result.is_ok(),
            "the root transition should still accept the same lease"
        );
        assert!(matches!(
            machine.snapshot().phase,
            crate::workflow::Phase::StageImplRunning { ref task_id, .. } if task_id == "wf-task-fu"
        ));
    }

    /// R2-2: an unsafe/malformed lease-bound workflow task id is rejected as a 400 BEFORE any
    /// reservation or workflow advance, and creates no registry row.
    #[tokio::test]
    async fn enforced_submit_rejects_unsafe_workflow_task_id_before_begin() {
        let (state, machine) =
            enforced_state_at_stage_ready_for_test("wf-id", "plan-id", "base-id");
        let lease = implement_lease_for(
            &state.signing_key,
            "wf-id",
            "plan-id",
            "base-id",
            1,
            1,
            "bad id",
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            wire::HEADER_WORKFLOW_LEASE,
            axum::http::HeaderValue::from_str(&lease).unwrap(),
        );
        let result = submit_task(
            State(state.clone()),
            headers,
            Json(SubmitTaskRequest {
                provider: ProviderKind::Nvidia,
                model: None,
                client_turn_id: None,
                prompt: "x".to_string(),
                attachments: vec![],
                intent: Some("implement".to_string()),
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
                workflow_task_id: Some("bad id".to_string()),
                auto_workflow: None,
                required_app: None,
            }),
        )
        .await;
        assert!(
            matches!(result, Err(ref e) if e.status == StatusCode::BAD_REQUEST),
            "unsafe explicit workflow task ids must be rejected as malformed input"
        );
        assert_eq!(
            machine.snapshot().phase,
            crate::workflow::Phase::StageReady { stage_id: 1 },
            "invalid id must be rejected before the workflow begins"
        );
        assert!(
            state.registry.get("bad id").is_err(),
            "invalid id must not create a registry row"
        );
    }

    /// R2-3: if the registry insert fails AFTER the workflow accept advanced the machine, the
    /// accept is rolled back so the workflow returns to StageReady instead of wedging in
    /// StageImplRunning with no task. Reproduced with a pre-existing row at the bound id.
    #[tokio::test]
    async fn enforced_submit_rolls_back_when_bound_session_insert_fails() {
        let (state, machine) =
            enforced_state_at_stage_ready_for_test("wf-dupe", "plan-dupe", "base-dupe");
        // Pre-occupy the bound id so create_session_with_id fails the primary-key insert.
        state
            .registry
            .create_session_with_id(
                "task-dupe".to_string(),
                NewSession {
                    provider: ProviderKind::Nvidia,
                    model_alias: None,
                    prompt: "pre-existing row".to_string(),
                    attachments: vec![],
                    one_shot: true,
                    expects_followup: false,
                    parent_task_id: None,
                },
            )
            .unwrap();
        let lease = implement_lease_for(
            &state.signing_key,
            "wf-dupe",
            "plan-dupe",
            "base-dupe",
            1,
            1,
            "task-dupe",
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            wire::HEADER_WORKFLOW_LEASE,
            axum::http::HeaderValue::from_str(&lease).unwrap(),
        );
        let result = submit_task(
            State(state.clone()),
            headers,
            Json(SubmitTaskRequest {
                provider: ProviderKind::Nvidia,
                model: None,
                client_turn_id: None,
                prompt: "x".to_string(),
                attachments: vec![],
                intent: Some("implement".to_string()),
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
                workflow_task_id: Some("task-dupe".to_string()),
                auto_workflow: None,
                required_app: None,
            }),
        )
        .await;
        assert!(
            result.is_err(),
            "a duplicate explicit registry id must reject the submit"
        );
        assert_eq!(
            machine.snapshot().phase,
            crate::workflow::Phase::StageReady { stage_id: 1 },
            "registry create failure after accept must roll back, not wedge in-flight"
        );
    }
}
