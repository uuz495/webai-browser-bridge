use crate::audit::AuditLog;
use crate::provider::ProviderKind;
use crate::session::{ExpectedResultContract, SessionRecord, SessionState, TabState, TaskOutcome};
use chrono::{SecondsFormat, Utc};
use rusqlite::types::Type;
use rusqlite::{params, Connection, OptionalExtension, Row};
use std::collections::BTreeMap;
use std::path::Path;
#[cfg(test)]
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;
use tracing::warn;
use uuid::Uuid;

const SELECT_COLUMNS: &str = "id, provider, model_alias, model_id, state, prompt, attachments_json, out_dir, one_shot, expects_followup, parent_task_id, conversation_seq, intent, queue_group_id, not_before, model_attempt, retry_mode, mini_retry_reconstructable, tab_state, tab_deadline, result_text, error_kind, error_message, created_at, queued_at, started_at, attempt_started_at, completed_at, updated_at, confirmed_at, reaped_at";
const SESSION_COPY_COLUMNS: &str = "id, provider, model_alias, model_id, expected_result_role, activity_requirement, state, prompt, attachments_json, out_dir, one_shot, expects_followup, parent_task_id, conversation_seq, intent, chatgpt_project, queue_group_id, not_before, model_attempt, retry_mode, mini_retry_reconstructable, tab_state, tab_deadline, result_text, error_kind, error_message, created_at, queued_at, started_at, attempt_started_at, completed_at, updated_at, confirmed_at, reaped_at";

/// Stage M: states a follow-up child can be in that still HOLD the parent tab lease — i.e. a child
/// that is queued to drive, or is actively driving, the parent's kept-open tab. While ANY child is in
/// one of these states, the parent must not accept a SECOND follow-up (single-driver lease) and the
/// reaper must not close the parent tab (it is in use / about to be used).
const ACTIVE_FOLLOWUP_STATES: [SessionState; 4] = [
    SessionState::Queued,
    SessionState::Running,
    SessionState::Deferred,
    SessionState::Cancelling,
];
const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_secs(5);
pub const RECOVERY_PAGE_SIZE: usize = 512;

#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("session not found: {0}")]
    NotFound(String),
    #[error("registry mutex poisoned")]
    Poisoned,
    #[error("invalid state transition for {id}: {from} -> {to}")]
    InvalidTransition {
        id: String,
        from: SessionState,
        to: SessionState,
    },
    #[error("follow-up rejected: {0}")]
    FollowupRejected(#[from] FollowupReject),
    #[error("invalid archive digest metadata: {0}")]
    InvalidArchiveDigest(String),
    #[error("tab hold rejected: {0}")]
    TabHoldRejected(String),
    #[error("idempotency key was already used for a different submission")]
    IdempotencyConflict,
    #[error("invalid persisted result contract: {0}")]
    InvalidResultContract(String),
    #[error("registry schema migration failed: {0}")]
    SchemaMigration(String),
    #[cfg(test)]
    #[error("injected transition failure before commit")]
    InjectedTransitionFailure,
    #[cfg(test)]
    #[error("injected archive failure before {0} commit")]
    InjectedArchiveFailure(&'static str),
    #[error("archive operation claim was lost for task {task_id}, operation {operation}")]
    ArchiveClaimLost { task_id: String, operation: String },
}

impl RegistryError {
    pub fn is_sqlite_busy(&self) -> bool {
        matches!(
            self,
            Self::Sqlite(rusqlite::Error::SqliteFailure(error, _))
                if matches!(
                    error.code,
                    rusqlite::ffi::ErrorCode::DatabaseBusy
                        | rusqlite::ffi::ErrorCode::DatabaseLocked
                )
        )
    }
}

#[derive(Debug, Clone)]
pub struct NewSession {
    pub provider: ProviderKind,
    pub model_alias: Option<String>,
    pub prompt: String,
    pub attachments: Vec<String>,
    pub one_shot: bool,
    pub expects_followup: bool,
    /// Stage M: parent task whose kept-open tab this follow-up reuses. `None` for a root session.
    pub parent_task_id: Option<String>,
}

#[derive(Debug)]
pub enum IdempotentSessionCreate {
    Created(SessionRecord),
    Existing(SessionRecord),
}

/// Stage M: why an atomic follow-up accept was rejected. Surfaced to the API as a 4xx so the caller
/// can distinguish "tab gone / not reusable" from "another follow-up already holds the lease".
#[derive(Debug, thiserror::Error)]
pub enum FollowupReject {
    #[error("parent task {0} not found")]
    ParentNotFound(String),
    #[error("parent task {0} is not a web-provider session; only web tabs can be reused")]
    ParentNotWeb(String),
    /// Stage M (review round-2 fix): the named parent is ITSELF a follow-up (`parent_task_id` set).
    /// Follow-up chains must always reference the ROOT task that owns the physical tab — never another
    /// follow-up — otherwise the lease/reclaim predicate (scoped to a row's DIRECT children) loses
    /// track of the single canonical tab owner and a sweep could close the tab out from under a
    /// grand-child follow-up. The whole chain shares ONE tab owned by the root.
    #[error("parent task {0} is itself a follow-up; send follow-ups against the ROOT task id (the one that owns the tab), not another follow-up")]
    ParentIsFollowup(String),
    /// Stage M (review round-2 fix): the follow-up's provider must match the parent's, because the
    /// follow-up drives the parent's existing tab/conversation via that provider's runner path. A
    /// mismatched provider would take the lease + extend the deadline yet never flow through the
    /// web-tab-reuse path, weakening the "follow-ups are normal same-provider sessions" invariant.
    #[error("follow-up against parent task {0} must use the parent's provider {1}, not {2}")]
    ProviderMismatch(String, ProviderKind, ProviderKind),
    #[error(
        "parent task {0} has no reusable kept-open tab (tab_state={1}); submit a fresh task instead"
    )]
    ParentTabNotReusable(String, TabState),
    /// Stage M (review fix): the parent's tab is `Open` but the parent itself has NOT settled — it is
    /// still `Queued`/`Running` and is actively driving the tab (the tab is marked `Open` early, when
    /// the run starts, as a crash-recovery deadline safety-net — `api.rs` `run_session_body`). A
    /// follow-up must wait until the parent reaches `Done`/`Confirmed`, otherwise parent and child
    /// would drive the same browser tab concurrently when the web lane capacity is > 1.
    #[error("parent task {0} is still {1}; wait until it finishes before sending a follow-up")]
    ParentNotSettled(String, SessionState),
    #[error("parent task {0} already has an in-progress follow-up ({1}); only one follow-up may drive the tab at a time")]
    LeaseHeld(String, String),
}

/// Stage M (review fix): outcome of an atomic `begin_tab_reclaim` close-claim. The reaper calls this
/// under the registry lock immediately before any async browser close, so the claim and a concurrent
/// `accept_followup` (which requires `tab_state==Open`) are mutually exclusive.
#[derive(Debug)]
pub enum TabReclaimClaim {
    /// The tab was `Open`/`Reclaiming` and is now flipped to `Reclaiming` (this caller owns the
    /// reclaim). The caller may proceed with the async close, then mark it `Reclaimed`.
    Claimed(SessionRecord),
    /// An accepted follow-up (or a caller-supplied predicate, e.g. a deadline pushed into the future)
    /// means the tab must NOT be closed; the caller defers. The tab is left untouched (`Open`).
    Blocked {
        record: SessionRecord,
        reason: String,
    },
    /// There is no `Open` web tab to protect (non-web provider, or the tab is already
    /// `Closed`/`Reclaimed`/`Orphaned`/`None`). No flip happened; the caller may proceed with its
    /// reap/close, which is a safe no-op for these states.
    NoOpenTab(SessionRecord),
}

#[derive(Debug)]
pub struct Registry {
    conn: Mutex<Connection>,
    audit: AuditLog,
    #[cfg(test)]
    fail_transition_before_commit: AtomicBool,
    #[cfg(test)]
    mark_running_busy_failures: AtomicUsize,
    #[cfg(test)]
    fail_archive_commit_before_commit: AtomicBool,
    #[cfg(test)]
    fail_archive_complete_before_commit: AtomicBool,
}

#[derive(Debug, Clone)]
pub struct TransitionOutcome {
    pub record: SessionRecord,
    pub transitioned: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryCursor {
    sort_key: String,
    id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveOutboxEntry {
    pub task_id: String,
    pub operation: String,
    pub kind: String,
    pub source_path: String,
    pub archived_path: String,
    pub content_bytes: u64,
    pub sha256: String,
    pub phase: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewArchiveOutboxEntry {
    pub kind: String,
    pub source_path: String,
    pub archived_path: String,
    pub content_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveOperationEntry {
    pub task_id: String,
    pub operation: String,
    pub owner_instance: String,
    pub owner_token: String,
}

impl RecoveryCursor {
    pub fn from_record(state: SessionState, record: &SessionRecord) -> Self {
        let sort_key = match state {
            SessionState::Queued => record.queued_at.clone(),
            SessionState::Deferred => record
                .not_before
                .clone()
                .unwrap_or_else(|| record.queued_at.clone()),
            SessionState::Running => record
                .attempt_started_at
                .clone()
                .or_else(|| record.started_at.clone())
                .unwrap_or_else(|| record.queued_at.clone()),
            SessionState::Cancelling => record.updated_at.clone(),
            _ => record.created_at.clone(),
        };
        Self {
            sort_key,
            id: record.id.clone(),
        }
    }
}

impl Registry {
    pub fn open(path: &Path) -> Result<Self, RegistryError> {
        Self::open_with_audit(path, AuditLog::disabled())
    }

    pub(crate) fn open_with_audit(path: &Path, audit: AuditLog) -> Result<Self, RegistryError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?;
        }
        let conn = Connection::open(path)?;
        configure_connection(&conn)?;
        let registry = Self {
            conn: Mutex::new(conn),
            audit,
            #[cfg(test)]
            fail_transition_before_commit: AtomicBool::new(false),
            #[cfg(test)]
            mark_running_busy_failures: AtomicUsize::new(0),
            #[cfg(test)]
            fail_archive_commit_before_commit: AtomicBool::new(false),
            #[cfg(test)]
            fail_archive_complete_before_commit: AtomicBool::new(false),
        };
        registry.init_schema()?;
        Ok(registry)
    }

    pub fn in_memory() -> Result<Self, RegistryError> {
        Self::in_memory_with_audit(AuditLog::disabled())
    }

    pub(crate) fn in_memory_with_audit(audit: AuditLog) -> Result<Self, RegistryError> {
        let conn = Connection::open_in_memory()?;
        configure_connection(&conn)?;
        let registry = Self {
            conn: Mutex::new(conn),
            audit,
            #[cfg(test)]
            fail_transition_before_commit: AtomicBool::new(false),
            #[cfg(test)]
            mark_running_busy_failures: AtomicUsize::new(0),
            #[cfg(test)]
            fail_archive_commit_before_commit: AtomicBool::new(false),
            #[cfg(test)]
            fail_archive_complete_before_commit: AtomicBool::new(false),
        };
        registry.init_schema()?;
        Ok(registry)
    }

    pub fn create_session(&self, new_session: NewSession) -> Result<SessionRecord, RegistryError> {
        let id = format!("task-{}", Uuid::new_v4().simple());
        self.create_session_with_id(id, new_session)
    }

    /// Create a session with an EXPLICIT id (S6 enforce boundary): the daemon binds a verified
    /// implement/review lease's `task_id` to the registry task it accepts (review R1-f1), so the
    /// returned task id equals the lease's. A duplicate id fails the primary-key insert (the
    /// caller has already durably reserved the id via the workflow store, so a collision is a
    /// rejected double-accept, not a silent overwrite). The cooperative path uses the generated
    /// id via `create_session`.
    pub fn create_session_with_id(
        &self,
        id: String,
        new_session: NewSession,
    ) -> Result<SessionRecord, RegistryError> {
        let now = now_rfc3339();
        // R3-1: INSERT + read-back must be ALL-OR-NOTHING. A bare INSERT followed by a
        // separate `self.get(&id)` could commit the row and then fail the read-back (transient
        // DB error), returning Err while a queued row persists — which, on the enforce accept
        // path, rolls back the workflow but leaves a ghost task. Do both in one transaction
        // (mirrors `accept_followup`), so a read-back failure discards the insert.
        let conn = self.conn()?;
        let tx = conn.unchecked_transaction()?;
        insert_session_row(&tx, &id, &new_session, &now)?;
        let record = record_by_id(&tx, &id)?;
        tx.commit()?;
        Ok(record)
    }

    /// Atomically create a root session and bind the caller's idempotency key to it. Replaying the
    /// same key and request digest returns the original row; reusing a key for different content
    /// fails closed. The mapping and session share one transaction, so a dropped HTTP response can
    /// be retried without creating a second provider run.
    pub fn create_session_idempotent(
        &self,
        idempotency_key: &str,
        request_sha256: &str,
        intent: Option<&str>,
        mini_retry_reconstructable: bool,
        new_session: NewSession,
    ) -> Result<IdempotentSessionCreate, RegistryError> {
        let conn = self.conn()?;
        let tx = conn.unchecked_transaction()?;
        let existing = tx
            .query_row(
                "SELECT request_sha256, task_id FROM submission_idempotency WHERE idempotency_key = ?1",
                params![idempotency_key],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        if let Some((existing_sha256, task_id)) = existing {
            if existing_sha256 != request_sha256 {
                return Err(RegistryError::IdempotencyConflict);
            }
            let record = record_by_id(&tx, &task_id)?;
            tx.commit()?;
            return Ok(IdempotentSessionCreate::Existing(record));
        }

        let id = format!("task-{}", Uuid::new_v4().simple());
        let now = now_rfc3339();
        insert_session_row(&tx, &id, &new_session, &now)?;
        tx.execute(
            "UPDATE sessions
             SET intent = ?2, queue_group_id = ?1, mini_retry_reconstructable = ?3
             WHERE id = ?1",
            params![id, intent, mini_retry_reconstructable],
        )?;
        tx.execute(
            "INSERT INTO submission_idempotency (
                 idempotency_key, request_sha256, task_id, created_at
             ) VALUES (?1, ?2, ?3, ?4)",
            params![idempotency_key, request_sha256, id, now],
        )?;
        let record = record_by_id(&tx, &id)?;
        tx.commit()?;
        Ok(IdempotentSessionCreate::Created(record))
    }

    /// Recover an already accepted idempotent submission without creating or spawning work. The
    /// request digest must match the original mapping, so a leaked key cannot be rebound to different
    /// content. Used by the Gateway after an ambiguous response or process restart.
    pub fn recover_idempotent_session(
        &self,
        idempotency_key: &str,
        request_sha256: &str,
    ) -> Result<SessionRecord, RegistryError> {
        let conn = self.conn()?;
        let (stored_sha256, task_id) = conn
            .query_row(
                "SELECT request_sha256, task_id
                 FROM submission_idempotency
                 WHERE idempotency_key = ?1",
                params![idempotency_key],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?
            .ok_or_else(|| RegistryError::NotFound(idempotency_key.to_string()))?;
        if stored_sha256 != request_sha256 {
            return Err(RegistryError::IdempotencyConflict);
        }
        record_by_id(&conn, &task_id)
    }

    pub fn get(&self, id: &str) -> Result<SessionRecord, RegistryError> {
        let conn = self.conn()?;
        record_by_id(&conn, id)
    }

    pub fn set_chatgpt_project(
        &self,
        id: &str,
        project: Option<&str>,
    ) -> Result<(), RegistryError> {
        let conn = self.conn()?;
        let changed = conn.execute(
            "UPDATE sessions SET chatgpt_project = ?1 WHERE id = ?2",
            params![project, id],
        )?;
        if changed == 0 {
            return Err(RegistryError::NotFound(id.to_string()));
        }
        Ok(())
    }

    pub fn chatgpt_project(&self, id: &str) -> Result<Option<String>, RegistryError> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT chatgpt_project FROM sessions WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| RegistryError::NotFound(id.to_string()))
    }

    pub fn set_required_app(
        &self,
        id: &str,
        required_app: Option<&str>,
    ) -> Result<(), RegistryError> {
        let conn = self.conn()?;
        if !session_exists(&conn, id)? {
            return Err(RegistryError::NotFound(id.to_string()));
        }
        match required_app {
            Some(app) => {
                conn.execute(
                    "INSERT INTO session_required_apps(task_id, required_app)
                     VALUES (?1, ?2)
                     ON CONFLICT(task_id) DO UPDATE SET required_app = excluded.required_app",
                    params![id, app],
                )?;
            }
            None => {
                conn.execute(
                    "DELETE FROM session_required_apps WHERE task_id = ?1",
                    params![id],
                )?;
            }
        }
        Ok(())
    }

    pub fn required_app(&self, id: &str) -> Result<Option<String>, RegistryError> {
        let conn = self.conn()?;
        if !session_exists(&conn, id)? {
            return Err(RegistryError::NotFound(id.to_string()));
        }
        conn.query_row(
            "SELECT required_app FROM session_required_apps WHERE task_id = ?1",
            params![id],
            |row| row.get(0),
        )
        .optional()
        .map_err(RegistryError::from)
    }

    pub fn expected_result_contract(
        &self,
        id: &str,
    ) -> Result<ExpectedResultContract, RegistryError> {
        let conn = self.conn()?;
        let values = conn
            .query_row(
                "SELECT expected_result_role, activity_requirement FROM sessions WHERE id = ?1",
                params![id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        let Some((result_role, activity_requirement)) = values else {
            return Err(RegistryError::NotFound(id.to_string()));
        };
        ExpectedResultContract::from_persisted(&result_role, &activity_requirement)
            .map_err(RegistryError::InvalidResultContract)
    }

    /// Return the root and every completed predecessor of a follow-up in canonical turn order.
    /// All follow-ups reference the root directly, so `conversation_seq` supplies the missing chain.
    pub fn conversation_turns_before(
        &self,
        task_id: &str,
    ) -> Result<Vec<SessionRecord>, RegistryError> {
        let conn = self.conn()?;
        let current = record_by_id(&conn, task_id)?;
        let Some(parent_id) = current.parent_task_id.as_deref() else {
            return Ok(Vec::new());
        };
        let mut stmt = conn.prepare(&format!(
            "SELECT {SELECT_COLUMNS}
             FROM sessions
             WHERE id = ?1
                OR (parent_task_id = ?1 AND conversation_seq < ?2)
             ORDER BY CASE WHEN id = ?1 THEN 0 ELSE conversation_seq END ASC, created_at ASC, id ASC"
        ))?;
        read_records(
            &mut stmt,
            params![
                parent_id,
                i64::try_from(current.conversation_seq).unwrap_or(i64::MAX)
            ],
        )
    }

    /// Atomically transition `id` to `next` and return the committed record plus whether this caller
    /// performed the transition. The state check, update, readback, and commit share one SQLite
    /// transaction while the registry connection mutex is held. A terminal self-transition is a
    /// read-only idempotent success: the first accepted terminal payload is immutable.
    fn transition_and_fetch(
        &self,
        id: &str,
        next: SessionState,
        update: impl FnOnce(&Connection) -> rusqlite::Result<usize>,
    ) -> Result<(SessionRecord, bool), RegistryError> {
        let conn = self.conn()?;
        let tx = conn.unchecked_transaction()?;
        let current = record_by_id(&tx, id)?;
        if !current.state.can_transition_to(next) {
            return Err(RegistryError::InvalidTransition {
                id: id.to_string(),
                from: current.state,
                to: next,
            });
        }
        if current.state == next && current.state.is_terminal() {
            tx.commit()?;
            return Ok((current, false));
        }
        let was_real_transition = current.state != next;
        let changed = update(&tx)?;
        if changed == 0 {
            return Err(RegistryError::NotFound(id.to_string()));
        }
        #[cfg(test)]
        if next.is_terminal()
            && self
                .fail_transition_before_commit
                .swap(false, Ordering::SeqCst)
        {
            return Err(RegistryError::InjectedTransitionFailure);
        }
        let updated = record_by_id(&tx, id)?;
        tx.commit()?;
        Ok((updated, was_real_transition))
    }

    #[cfg(test)]
    pub fn inject_transition_failure_before_commit(&self) {
        self.fail_transition_before_commit
            .store(true, Ordering::SeqCst);
    }

    /// Stage M — ATOMIC accept-and-lease of a follow-up against a parent's kept-open tab.
    ///
    /// Holds the connection mutex across the ENTIRE check + insert + parent-deadline extension, so the
    /// per-parent SINGLE-DRIVER lease is enforced exactly like the Stage-K terminal audit: every
    /// concurrent caller reads parent state under the SAME lock, so only the FIRST sees zero active
    /// children and gets to insert one; a second concurrent follow-up sees the just-inserted child as
    /// `queued` and is rejected with `LeaseHeld`. The lease is the EXISTENCE of a non-terminal child
    /// (queued/running) — it is implicitly released when that child terminalizes, with no extra column
    /// to leak.
    ///
    /// Preconditions checked under the lock (else `Err(FollowupReject)` and NO row is created):
    ///   - parent exists,
    ///   - parent is a web provider (only web tabs can be reused),
    ///   - parent's `tab_state` is `Open` (a kept-open, reusable tab; `closed`/`reclaimed`/`orphaned`/
    ///     `none` are not reusable),
    ///   - parent has NO active follow-up child (queued or running).
    ///
    /// On success the child row is inserted (Queued, `parent_task_id` set) AND the parent's tab
    /// deadline is extended to `new_parent_deadline` (so the reaper's normal sweep won't reclaim the
    /// tab while the accepted follow-up runs). Returns the freshly created child record.
    pub fn accept_followup(
        &self,
        parent_id: &str,
        child: NewSession,
        new_parent_deadline: &str,
    ) -> Result<SessionRecord, RegistryError> {
        match self.accept_followup_inner(parent_id, child, new_parent_deadline, None)? {
            IdempotentSessionCreate::Created(record) => Ok(record),
            IdempotentSessionCreate::Existing(_) => {
                unreachable!("non-idempotent follow-up accept cannot replay")
            }
        }
    }

    /// Atomically bind a caller-owned logical turn id to a follow-up child. The mapping, child
    /// insert, conversation sequence, and parent tab lease extension commit together. A retry after
    /// an ambiguous response returns the existing child before checking the current lease, avoiding
    /// a false `LeaseHeld` response caused by the caller's own first attempt.
    pub fn accept_followup_idempotent(
        &self,
        parent_id: &str,
        idempotency_key: &str,
        request_sha256: &str,
        child: NewSession,
        new_parent_deadline: &str,
    ) -> Result<IdempotentSessionCreate, RegistryError> {
        self.accept_followup_inner(
            parent_id,
            child,
            new_parent_deadline,
            Some((idempotency_key, request_sha256)),
        )
    }

    fn accept_followup_inner(
        &self,
        parent_id: &str,
        child: NewSession,
        new_parent_deadline: &str,
        idempotency: Option<(&str, &str)>,
    ) -> Result<IdempotentSessionCreate, RegistryError> {
        let conn = self.conn()?;
        if let Some((idempotency_key, request_sha256)) = idempotency {
            let existing = conn
                .query_row(
                    "SELECT request_sha256, task_id FROM submission_idempotency WHERE idempotency_key = ?1",
                    params![idempotency_key],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()?;
            if let Some((existing_sha256, task_id)) = existing {
                if existing_sha256 != request_sha256 {
                    return Err(RegistryError::IdempotencyConflict);
                }
                return Ok(IdempotentSessionCreate::Existing(record_by_id(
                    &conn, &task_id,
                )?));
            }
        }
        // 1) Parent must exist and be a reusable web tab.
        let parent = match record_by_id(&conn, parent_id) {
            Ok(parent) => parent,
            Err(RegistryError::NotFound(_)) => {
                return Err(RegistryError::FollowupRejected(
                    FollowupReject::ParentNotFound(parent_id.to_string()),
                ));
            }
            Err(other) => return Err(other),
        };
        if !parent.provider.is_web() {
            return Err(RegistryError::FollowupRejected(
                FollowupReject::ParentNotWeb(parent_id.to_string()),
            ));
        }
        // 1a) The parent must be the ROOT task that owns the tab, never another follow-up (review
        //     round-2 fix). A follow-up's `opened-tab.json` records the ROOT's #ckpt nonce (it reused
        //     the root's tab), so allowing a grand-child follow-up against it would alias the same
        //     physical tab under a different parent row — and the lease + `begin_tab_reclaim` predicate
        //     (scoped to a row's DIRECT children) would lose the single canonical owner: when the root's
        //     deadline lapsed, the reaper, seeing no DIRECT child of the root, could close the tab while
        //     a grand-child is still driving it. Forcing every follow-up to reference the root keeps the
        //     entire chain as direct children of one owner.
        if parent.parent_task_id.is_some() {
            return Err(RegistryError::FollowupRejected(
                FollowupReject::ParentIsFollowup(parent_id.to_string()),
            ));
        }
        // 1a') The follow-up must use the SAME provider as the parent — it drives the parent's existing
        //      tab/conversation through that provider's runner path. A mismatched provider would acquire
        //      the lease and extend the deadline but never flow through the web-tab-reuse path.
        if child.provider != parent.provider {
            return Err(RegistryError::FollowupRejected(
                FollowupReject::ProviderMismatch(
                    parent_id.to_string(),
                    parent.provider,
                    child.provider,
                ),
            ));
        }
        if parent.tab_state != TabState::Open {
            return Err(RegistryError::FollowupRejected(
                FollowupReject::ParentTabNotReusable(parent_id.to_string(), parent.tab_state),
            ));
        }
        // 1b) Parent must be SETTLED, not merely tab_state==Open (review fix, finding 3). The tab is
        //     marked Open EARLY — when the run starts — as a crash-recovery deadline safety-net, so a
        //     still-Running parent has an Open tab while it is actively driving the browser. Accepting
        //     a follow-up then would let parent and child drive the SAME tab concurrently when the web
        //     lane capacity is > 1. Only a parent that has reached Done/Confirmed (its turn is over,
        //     tab kept open for reuse) is a valid follow-up target.
        if parent.terminal_outcome() != Some(TaskOutcome::Success)
            || !matches!(parent.state, SessionState::Done | SessionState::Confirmed)
        {
            return Err(RegistryError::FollowupRejected(
                FollowupReject::ParentNotSettled(parent_id.to_string(), parent.state),
            ));
        }
        // 2) Single-driver lease: no queued/running child may already hold the tab. Checked under the
        //    same lock as the insert below, so two racing accepts cannot both pass this gate.
        if let Some(active) = active_followup_child_id(&conn, parent_id)? {
            return Err(RegistryError::FollowupRejected(FollowupReject::LeaseHeld(
                parent_id.to_string(),
                active,
            )));
        }
        // 3) Insert the child (Queued) with the parent link, then extend the parent deadline — both
        //    inside ONE SQL transaction (review fix, finding 4) so the pair is all-or-nothing. Without
        //    it, the INSERT and UPDATE are separate autocommit statements: if the deadline UPDATE (or
        //    a later read) failed, a Queued child row would persist as a phantom lease — blocking every
        //    future follow-up (LeaseHeld) AND every reaper close (active-child defer) forever, wedging
        //    the tab. The held conn-mutex serialises callers; the transaction makes the write atomic.
        let id = format!("task-{}", Uuid::new_v4().simple());
        let now = now_rfc3339();
        let attachments_json = serde_json::to_string(&child.attachments)?;
        let expected = ExpectedResultContract::for_submission_with_prompt(
            child.provider,
            child.model_alias.as_deref(),
            &child.prompt,
        );
        let tx = conn.unchecked_transaction()?;
        let conversation_seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(conversation_seq), 0) + 1 FROM sessions WHERE parent_task_id = ?1",
            params![parent_id],
            |row| row.get(0),
        )?;
        tx.execute(
            "INSERT INTO sessions (
                id, provider, model_alias, model_id, expected_result_role,
                activity_requirement, state, prompt, attachments_json,
                out_dir, one_shot, expects_followup, parent_task_id, conversation_seq, tab_state, tab_deadline,
                result_text, error_kind, error_message, created_at, queued_at,
                started_at, completed_at, updated_at, confirmed_at, reaped_at
            ) VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6, ?7, ?8, NULL, ?9, ?10, ?11, ?12, ?13, NULL, NULL, NULL, NULL, ?14, ?15, NULL, NULL, ?16, NULL, NULL)",
            params![
                id,
                child.provider.to_string(),
                child.model_alias.as_deref(),
                expected.result_role.to_string(),
                expected.activity_requirement.to_string(),
                SessionState::Queued.to_string(),
                child.prompt.as_str(),
                attachments_json,
                child.one_shot,
                child.expects_followup,
                parent_id,
                conversation_seq,
                TabState::None.to_string(),
                now,
                now,
                now,
            ],
        )?;
        // Extend the parent's tab deadline so a sweep cannot reclaim the in-use tab. We update the
        // deadline only (not tab_state) — the parent stays Open. The close-time atomic claim in the
        // reaper also defends against a sweep that already SELECTED the parent before this reset (it
        // re-reads the row + child set under the lock and flips Open->Reclaiming before any close), so
        // this is the proactive half of a belt-and-braces guard.
        tx.execute(
            "UPDATE sessions SET tab_deadline = ?2, updated_at = ?3 WHERE id = ?1",
            params![parent_id, new_parent_deadline, now],
        )?;
        if let Some((idempotency_key, request_sha256)) = idempotency {
            tx.execute(
                "INSERT INTO submission_idempotency (
                     idempotency_key, request_sha256, task_id, created_at
                 ) VALUES (?1, ?2, ?3, ?4)",
                params![idempotency_key, request_sha256, id, now],
            )?;
        }
        // Read the new child row INSIDE the transaction (review round-2 fix): a fallible read AFTER
        // commit could fail once the child is already durable, returning Err to the caller while a
        // Queued child persists — the very phantom-lease wedge the transaction is meant to prevent.
        // `Transaction` derefs to `Connection`, so this uses the same in-progress transaction; if it
        // fails, the `?` drops `tx` un-committed and the whole accept rolls back.
        let record = record_by_id(&tx, &id)?;
        tx.commit()?;
        Ok(IdempotentSessionCreate::Created(record))
    }

    /// Stage M — is there an active (queued/running) follow-up child for `parent_id`? Used by the
    /// reaper's close-time recheck (point 4 of the review requirement): a sweep may have SELECTED the
    /// parent tab before a follow-up accept reset its deadline, so the reaper re-reads this at close
    /// time and refuses to close a tab whose parent has an in-flight follow-up.
    pub fn has_active_followup_child(&self, parent_id: &str) -> Result<bool, RegistryError> {
        let conn = self.conn()?;
        Ok(active_followup_child_id(&conn, parent_id)?.is_some())
    }

    /// Stage M (review fix, findings 1 & 2): ATOMICALLY claim a parent's kept-open tab for the reaper
    /// to close, closing the select→recheck→async-close TOCTOU.
    ///
    /// The reaper used to (a) re-read the row, (b) check `has_active_followup_child`, then (c) `await`
    /// the CDP close — and a follow-up accepted in the gap between (b) and (c) would see the tab still
    /// `Open`, insert a child + extend the deadline, and then get its tab closed underneath it. This
    /// method does the re-check AND a state flip in ONE critical section: while holding the connection
    /// mutex it re-reads the row, refuses if a follow-up child is active (or `extra_block` fires), and
    /// otherwise flips `tab_state Open -> Reclaiming`. Because `accept_followup` requires
    /// `tab_state==Open` under the SAME mutex, once this returns `Claimed` no follow-up can be accepted
    /// against the tab, so the subsequent async close cannot race one.
    ///
    /// `Reclaiming` is also accepted as input (an interrupted reclaim — daemon crashed mid-close): the
    /// flip is idempotent and the tab sweep re-selects `Reclaiming` tabs, so a crash cannot leak a tab.
    /// `extra_block` is evaluated on the FRESH record under the lock for caller-specific defer rules
    /// (the tab sweep passes a "deadline pushed into the future" check; `confirm_done` passes none).
    pub fn begin_tab_reclaim(
        &self,
        task_id: &str,
        extra_block: impl FnOnce(&SessionRecord) -> Option<String>,
    ) -> Result<TabReclaimClaim, RegistryError> {
        let conn = self.conn()?;
        let session = record_by_id(&conn, task_id)?;
        // Nothing to claim: non-web; a FOLLOW-UP CHILD (review round-3 fix — it reuses the ROOT's tab
        // and never OWNS one, so it must never be claimed as a tab owner; its `opened-tab.json` carries
        // the root's nonce, so claiming/closing it would alias the root's physical tab); a still-active
        // (non-terminal) session that owns its OWN tab (never flip a tab out from under a running task —
        // its tab is marked Open early as a deadline safety-net, not as a reusable kept-open tab); or a
        // tab already closed/reclaimed/orphaned/none. The caller proceeds; its close is a safe no-op.
        if !session.provider.is_web()
            || session.parent_task_id.is_some()
            || !session.state.is_terminal()
            || !matches!(session.tab_state, TabState::Open | TabState::Reclaiming)
        {
            return Ok(TabReclaimClaim::NoOpenTab(session));
        }
        // Defer if a follow-up is in flight on this tab (the invariant the reviewer required).
        if let Some(active) = active_followup_child_id(&conn, task_id)? {
            return Ok(TabReclaimClaim::Blocked {
                reason: format!(
                    "close-time recheck: an accepted follow-up ({active}) is in progress on this tab; deferring reclaim"
                ),
                record: session,
            });
        }
        // Caller-specific defer (e.g. the deadline was extended after the sweep selected this row).
        if let Some(reason) = extra_block(&session) {
            return Ok(TabReclaimClaim::Blocked {
                reason,
                record: session,
            });
        }
        // Flip Open/Reclaiming -> Reclaiming under the lock. The guarded WHERE is belt-and-braces (we
        // already hold the mutex); it documents the precondition and is idempotent for a resumed claim.
        let now = now_rfc3339();
        conn.execute(
            "UPDATE sessions SET tab_state = ?2, updated_at = ?3 \
             WHERE id = ?1 AND tab_state IN ('open', 'reclaiming')",
            params![task_id, TabState::Reclaiming.to_string(), now],
        )?;
        Ok(TabReclaimClaim::Claimed(record_by_id(&conn, task_id)?))
    }

    pub fn list(
        &self,
        limit: usize,
        provider: Option<ProviderKind>,
        state: Option<SessionState>,
    ) -> Result<Vec<SessionRecord>, RegistryError> {
        let limit = i64::try_from(limit.max(1)).unwrap_or(i64::MAX);
        let conn = self.conn()?;
        match (provider, state) {
            (Some(provider), Some(state)) => {
                let provider = provider.to_string();
                let state = state.to_string();
                let mut stmt = conn.prepare(&format!(
                    "SELECT {SELECT_COLUMNS} FROM sessions WHERE provider = ?1 AND state = ?2 ORDER BY created_at DESC LIMIT ?3"
                ))?;
                read_records(&mut stmt, params![provider, state, limit])
            }
            (Some(provider), None) => {
                let provider = provider.to_string();
                let mut stmt = conn.prepare(&format!(
                    "SELECT {SELECT_COLUMNS} FROM sessions WHERE provider = ?1 ORDER BY created_at DESC LIMIT ?2"
                ))?;
                read_records(&mut stmt, params![provider, limit])
            }
            (None, Some(state)) => {
                let state = state.to_string();
                let mut stmt = conn.prepare(&format!(
                    "SELECT {SELECT_COLUMNS} FROM sessions WHERE state = ?1 ORDER BY created_at DESC LIMIT ?2"
                ))?;
                read_records(&mut stmt, params![state, limit])
            }
            (None, None) => {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {SELECT_COLUMNS} FROM sessions ORDER BY created_at DESC LIMIT ?1"
                ))?;
                read_records(&mut stmt, params![limit])
            }
        }
    }

    /// Keyset-paginated startup recovery query. Unlike the operator-facing newest-first `list`,
    /// this is FIFO and has no global row cap, so old durable work cannot disappear after restart.
    pub fn list_recovery_page(
        &self,
        state: SessionState,
        cursor: Option<&RecoveryCursor>,
        limit: usize,
    ) -> Result<Vec<SessionRecord>, RegistryError> {
        let order_expr = match state {
            SessionState::Queued => "queued_at",
            SessionState::Deferred => "COALESCE(not_before, queued_at)",
            SessionState::Running => "COALESCE(attempt_started_at, started_at, queued_at)",
            SessionState::Cancelling => "updated_at",
            _ => "created_at",
        };
        let state_value = state.to_string();
        let limit = i64::try_from(limit.max(1)).unwrap_or(i64::MAX);
        let conn = self.conn()?;
        match cursor {
            Some(cursor) => {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {SELECT_COLUMNS} FROM sessions
                     WHERE state = ?1
                       AND (({order_expr}) > ?2 OR (({order_expr}) = ?2 AND id > ?3))
                     ORDER BY {order_expr} ASC, id ASC LIMIT ?4"
                ))?;
                read_records(
                    &mut stmt,
                    params![state_value, &cursor.sort_key, &cursor.id, limit],
                )
            }
            None => {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {SELECT_COLUMNS} FROM sessions WHERE state = ?1
                     ORDER BY {order_expr} ASC, id ASC LIMIT ?2"
                ))?;
                read_records(&mut stmt, params![state_value, limit])
            }
        }
    }

    pub fn count_by_state(&self) -> Result<BTreeMap<String, usize>, RegistryError> {
        let conn = self.conn()?;
        let mut stmt =
            conn.prepare("SELECT state, COUNT(*) FROM sessions GROUP BY state ORDER BY state")?;
        let mut rows = stmt.query([])?;
        let mut out = BTreeMap::new();
        while let Some(row) = rows.next()? {
            let state: String = row.get(0)?;
            let count: i64 = row.get(1)?;
            out.insert(state, usize::try_from(count.max(0)).unwrap_or(usize::MAX));
        }
        Ok(out)
    }

    pub fn mark_running(&self, id: &str) -> Result<SessionRecord, RegistryError> {
        #[cfg(test)]
        if self
            .mark_running_busy_failures
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                remaining.checked_sub(1)
            })
            .is_ok()
        {
            return Err(RegistryError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                Some("injected mark_running busy failure".to_string()),
            )));
        }
        let now = now_rfc3339();
        self.transition_and_fetch(id, SessionState::Running, |conn| {
            conn.execute(
                "UPDATE sessions SET state = ?2, started_at = COALESCE(started_at, ?3), attempt_started_at = ?3, not_before = NULL, updated_at = ?3 WHERE id = ?1",
                params![id, SessionState::Running.to_string(), now],
            )
        })
        .map(|(record, _)| record)
    }

    #[cfg(test)]
    pub fn inject_mark_running_busy_failures(&self, count: usize) {
        self.mark_running_busy_failures
            .store(count, Ordering::SeqCst);
    }

    /// Persist dispatch metadata before a queued task is spawned. Keeping this separate from
    /// `NewSession` preserves the compatibility of the public registry construction helpers while
    /// allowing old databases to migrate additively.
    pub fn configure_dispatch(
        &self,
        id: &str,
        intent: Option<&str>,
        queue_group_id: &str,
        mini_retry_reconstructable: bool,
    ) -> Result<SessionRecord, RegistryError> {
        let now = now_rfc3339();
        {
            let conn = self.conn()?;
            let changed = conn.execute(
                "UPDATE sessions
                 SET intent = ?2,
                     queue_group_id = ?3,
                     mini_retry_reconstructable = ?4,
                     updated_at = ?5
                 WHERE id = ?1",
                params![id, intent, queue_group_id, mini_retry_reconstructable, now],
            )?;
            if changed == 0 {
                return Err(RegistryError::NotFound(id.to_string()));
            }
        }
        self.get(id)
    }

    /// Move a submitted task out of the active lane until its runner-provided retry deadline.
    pub fn mark_deferred(
        &self,
        id: &str,
        not_before: &str,
        retry_mode: &str,
        next_model_attempt: u32,
    ) -> Result<SessionRecord, RegistryError> {
        let now = now_rfc3339();
        self.transition_and_fetch(id, SessionState::Deferred, |conn| {
            conn.execute(
                "UPDATE sessions
                 SET state = ?2,
                     not_before = ?3,
                     retry_mode = ?4,
                     model_attempt = ?5,
                     error_kind = NULL,
                     error_message = NULL,
                     completed_at = NULL,
                     updated_at = ?6
                 WHERE id = ?1",
                params![
                    id,
                    SessionState::Deferred.to_string(),
                    not_before,
                    retry_mode,
                    next_model_attempt.max(1),
                    now
                ],
            )
        })
        .map(|(record, _)| record)
    }

    /// Re-enter the FIFO queue after a deferred deadline. The guarded transition prevents two
    /// restart timers from enqueuing the same attempt.
    pub fn requeue_deferred(&self, id: &str) -> Result<SessionRecord, RegistryError> {
        let now = now_rfc3339();
        let conn = self.conn()?;
        let current = record_by_id(&conn, id)?;
        if current.state != SessionState::Deferred {
            return Err(RegistryError::InvalidTransition {
                id: id.to_string(),
                from: current.state,
                to: SessionState::Queued,
            });
        }
        let changed = conn.execute(
            "UPDATE sessions
             SET state = ?2,
                 queued_at = ?3,
                 not_before = NULL,
                 updated_at = ?3
             WHERE id = ?1 AND state = ?4",
            params![
                id,
                SessionState::Queued.to_string(),
                now,
                SessionState::Deferred.to_string()
            ],
        )?;
        if changed == 0 {
            return Err(RegistryError::InvalidTransition {
                id: id.to_string(),
                from: current.state,
                to: SessionState::Queued,
            });
        }
        record_by_id(&conn, id)
    }

    pub fn set_out_dir(&self, id: &str, out_dir: String) -> Result<SessionRecord, RegistryError> {
        let now = now_rfc3339();
        {
            let conn = self.conn()?;
            let changed = conn.execute(
                "UPDATE sessions SET out_dir = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, out_dir, now],
            )?;
            if changed == 0 {
                return Err(RegistryError::NotFound(id.to_string()));
            }
        }
        self.get(id)
    }

    pub fn mark_tab_open(
        &self,
        id: &str,
        tab_deadline: Option<String>,
    ) -> Result<SessionRecord, RegistryError> {
        let now = now_rfc3339();
        {
            let conn = self.conn()?;
            let changed = conn.execute(
                "UPDATE sessions SET tab_state = ?2, tab_deadline = ?3, updated_at = ?4 WHERE id = ?1",
                params![id, TabState::Open.to_string(), tab_deadline, now],
            )?;
            if changed == 0 {
                return Err(RegistryError::NotFound(id.to_string()));
            }
        }
        self.get(id)
    }

    /// Refresh a terminal root's deadline without ever granting or resurrecting ownership. A reaper
    /// claim that changed Open to Reclaiming wins permanently; this update then becomes a no-op.
    pub fn refresh_terminal_tab_deadline_if_open(
        &self,
        id: &str,
        tab_deadline: String,
    ) -> Result<SessionRecord, RegistryError> {
        let now = now_rfc3339();
        let conn = self.conn()?;
        let current = record_by_id(&conn, id)?;
        if current.parent_task_id.is_some()
            || !current.provider.is_web()
            || !current.state.is_terminal()
        {
            return Ok(current);
        }
        conn.execute(
            "UPDATE sessions
             SET tab_deadline = ?2, updated_at = ?3
             WHERE id = ?1 AND tab_state = 'open'",
            params![id, tab_deadline, now],
        )?;
        record_by_id(&conn, id)
    }

    pub fn set_tab_state(
        &self,
        id: &str,
        tab_state: TabState,
    ) -> Result<SessionRecord, RegistryError> {
        let now = now_rfc3339();
        {
            let conn = self.conn()?;
            let changed = conn.execute(
                "UPDATE sessions SET tab_state = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, tab_state.to_string(), now],
            )?;
            if changed == 0 {
                return Err(RegistryError::NotFound(id.to_string()));
            }
        }
        self.get(id)
    }

    pub fn extend_tab_deadline(
        &self,
        id: &str,
        tab_deadline: String,
    ) -> Result<SessionRecord, RegistryError> {
        let now = now_rfc3339();
        {
            let conn = self.conn()?;
            let changed = conn.execute(
                "UPDATE sessions
                 SET one_shot = 0,
                     expects_followup = 1,
                     tab_state = CASE WHEN tab_state = 'none' THEN 'open' ELSE tab_state END,
                     tab_deadline = ?2,
                     updated_at = ?3
                 WHERE id = ?1",
                params![id, tab_deadline, now],
            )?;
            if changed == 0 {
                return Err(RegistryError::NotFound(id.to_string()));
            }
        }
        self.get(id)
    }

    /// Atomically extend a live, settled root's reusable-tab hold. The API performs a fresh CDP
    /// liveness check first; this second guarded check closes the race with a concurrent reaper claim.
    pub fn extend_reusable_root_tab_deadline(
        &self,
        id: &str,
        tab_deadline: String,
    ) -> Result<SessionRecord, RegistryError> {
        let now = now_rfc3339();
        let conn = self.conn()?;
        let current = record_by_id(&conn, id)?;
        if !current.provider.is_web()
            || current.parent_task_id.is_some()
            || current.terminal_outcome() != Some(TaskOutcome::Success)
            || !matches!(current.state, SessionState::Done | SessionState::Confirmed)
            || current.tab_state != TabState::Open
        {
            return Err(RegistryError::TabHoldRejected(format!(
                "task {id} is not a settled root with an Open owned tab"
            )));
        }
        let changed = conn.execute(
            "UPDATE sessions
             SET one_shot = 0,
                 expects_followup = 1,
                 tab_deadline = ?2,
                 updated_at = ?3
             WHERE id = ?1
               AND parent_task_id IS NULL
               AND state IN ('done', 'confirmed')
               AND tab_state = 'open'",
            params![id, tab_deadline, now],
        )?;
        if changed != 1 {
            return Err(RegistryError::TabHoldRejected(format!(
                "task {id} lost reusable Open-tab ownership"
            )));
        }
        record_by_id(&conn, id)
    }

    pub fn mark_done(
        &self,
        id: &str,
        model_id: Option<String>,
        text: String,
        out_dir: Option<String>,
    ) -> Result<SessionRecord, RegistryError> {
        self.mark_done_with_outcome(id, model_id, text, out_dir)
            .map(|outcome| outcome.record)
    }

    pub fn mark_done_with_outcome(
        &self,
        id: &str,
        model_id: Option<String>,
        text: String,
        out_dir: Option<String>,
    ) -> Result<TransitionOutcome, RegistryError> {
        let now = now_rfc3339();
        // Atomic check+update+readback (single lock) — see transition_and_fetch: makes this terminal
        // transition exactly-once so the audit below is written exactly once even under a concurrent
        // same-task terminal call (review fix).
        let (record, transitioned) = self.transition_and_fetch(id, SessionState::Done, |conn| {
            conn.execute(
                "UPDATE sessions SET state = ?2, model_id = ?3, result_text = ?4, out_dir = COALESCE(?5, out_dir), completed_at = ?6, updated_at = ?6 WHERE id = ?1",
                params![id, SessionState::Done.to_string(), model_id, text, out_dir, now],
            )
        })?;
        // Centralized terminal audit: emitted HERE (not at the dispatch call site) so the recovery
        // path — which also calls mark_done/mark_error — is covered with no duplication and no gaps.
        // Metadata only; never prompt/result/attachment content (see crate::audit). Only on a REAL
        // transition: an idempotent re-mark of an already-Done task must not write a second line.
        if transitioned {
            self.audit.terminal(
                &record.id,
                record.provider,
                record.state,
                record.error_kind.as_deref(),
                record.prompt.len(),
                record.attachments.len(),
            );
        }
        Ok(TransitionOutcome {
            record,
            transitioned,
        })
    }

    pub fn mark_error(
        &self,
        id: &str,
        error_kind: &str,
        error_message: String,
    ) -> Result<SessionRecord, RegistryError> {
        self.mark_error_with_outcome(id, error_kind, error_message)
            .map(|outcome| outcome.record)
    }

    pub fn mark_error_with_outcome(
        &self,
        id: &str,
        error_kind: &str,
        error_message: String,
    ) -> Result<TransitionOutcome, RegistryError> {
        let now = now_rfc3339();
        // Atomic check+update+readback (single lock) so the audit below is exactly-once even under a
        // concurrent same-task terminal call (review fix; see transition_and_fetch / mark_done).
        let (record, transitioned) = self.transition_and_fetch(id, SessionState::Error, |conn| {
            conn.execute(
                "UPDATE sessions SET state = ?2, error_kind = ?3, error_message = ?4, completed_at = ?5, updated_at = ?5 WHERE id = ?1",
                params![id, SessionState::Error.to_string(), error_kind, error_message, now],
            )
        })?;
        // Centralized terminal audit (covers dispatch AND recovery; see mark_done). The audit logs
        // `error_kind` (a short stable classifier) but NEVER the operator-facing `error_message`.
        // Only on a REAL transition (an idempotent re-mark must not write a second line).
        if transitioned {
            self.audit.terminal(
                &record.id,
                record.provider,
                record.state,
                record.error_kind.as_deref(),
                record.prompt.len(),
                record.attachments.len(),
            );
        }
        Ok(TransitionOutcome {
            record,
            transitioned,
        })
    }

    pub fn mark_confirmed(&self, id: &str) -> Result<SessionRecord, RegistryError> {
        let now = now_rfc3339();
        self.transition_and_fetch(id, SessionState::Confirmed, |conn| {
            conn.execute(
                "UPDATE sessions SET state = ?2, confirmed_at = ?3, updated_at = ?3 WHERE id = ?1",
                params![id, SessionState::Confirmed.to_string(), now],
            )
        })
        .map(|(record, _)| record)
    }

    pub fn mark_reaped(&self, id: &str) -> Result<SessionRecord, RegistryError> {
        let now = now_rfc3339();
        self.transition_and_fetch(id, SessionState::Reaped, |conn| {
            conn.execute(
                "UPDATE sessions SET state = ?2, reaped_at = ?3, updated_at = ?3 WHERE id = ?1",
                params![id, SessionState::Reaped.to_string(), now],
            )
        })
        .map(|(record, _)| record)
    }

    pub fn request_cancel(&self, id: &str) -> Result<SessionRecord, RegistryError> {
        let conn = self.conn()?;
        let tx = conn.unchecked_transaction()?;
        let current = record_by_id(&tx, id)?;
        if current.state.is_terminal() || current.state == SessionState::Cancelling {
            tx.commit()?;
            return Ok(current);
        }
        if !current.state.can_transition_to(SessionState::Cancelling) {
            return Err(RegistryError::InvalidTransition {
                id: id.to_string(),
                from: current.state,
                to: SessionState::Cancelling,
            });
        }
        let now = now_rfc3339();
        tx.execute(
            "UPDATE sessions SET state = ?2, error_kind = 'cancelling', error_message = 'cancel requested through API', updated_at = ?3 WHERE id = ?1",
            params![id, SessionState::Cancelling.to_string(), now],
        )?;
        let updated = record_by_id(&tx, id)?;
        tx.commit()?;
        Ok(updated)
    }

    pub fn mark_cancelled(&self, id: &str) -> Result<SessionRecord, RegistryError> {
        self.mark_cancelled_with_outcome(id)
            .map(|outcome| outcome.record)
    }

    pub fn mark_cancelled_with_outcome(
        &self,
        id: &str,
    ) -> Result<TransitionOutcome, RegistryError> {
        let now = now_rfc3339();
        let (record, transitioned) =
            self.transition_and_fetch(id, SessionState::Cancelled, |conn| {
                conn.execute(
                    "UPDATE sessions SET state = ?2, error_kind = 'cancelled', error_message = 'cancel completed', completed_at = ?3, updated_at = ?3 WHERE id = ?1",
                    params![id, SessionState::Cancelled.to_string(), now],
                )
            })?;
        if transitioned {
            self.audit.terminal(
                &record.id,
                record.provider,
                record.state,
                record.error_kind.as_deref(),
                record.prompt.len(),
                record.attachments.len(),
            );
        }
        Ok(TransitionOutcome {
            record,
            transitioned,
        })
    }

    pub fn record_artifact(
        &self,
        task_id: &str,
        kind: &str,
        source_path: &str,
        archived_path: &str,
        content_bytes: u64,
        sha256: &str,
    ) -> Result<(), RegistryError> {
        let content_bytes = archive_digest_sql_values(content_bytes, sha256)?;
        let now = now_rfc3339();
        let conn = self.conn()?;
        conn.execute(
            "INSERT OR IGNORE INTO artifacts (task_id, kind, source_path, archived_path, content_bytes, sha256, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![task_id, kind, source_path, archived_path, content_bytes, sha256, now],
        )?;
        Ok(())
    }

    pub fn artifact_count_for_task(&self, task_id: &str) -> Result<usize, RegistryError> {
        let conn = self.conn()?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM artifacts WHERE task_id = ?1",
            params![task_id],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as usize)
    }

    /// Acquire the durable single-writer claim for one task archive operation. A live reaper may
    /// never steal a claim from its own process instance. Startup recovery, which runs before the
    /// daemon serves requests, may take over a claim left by a previous process instance.
    pub fn claim_archive_operation(
        &self,
        task_id: &str,
        operation: &str,
        owner_instance: &str,
        owner_token: &str,
        takeover_other_instance: bool,
    ) -> Result<bool, RegistryError> {
        let now = now_rfc3339();
        let conn = self.conn()?;
        let tx = conn.unchecked_transaction()?;
        let _ = record_by_id(&tx, task_id)?;
        let existing = tx
            .query_row(
                "SELECT owner_instance, owner_token FROM archive_operations
                 WHERE task_id = ?1 AND operation = ?2",
                params![task_id, operation],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        let claimed = match existing {
            None => {
                tx.execute(
                    "INSERT INTO archive_operations
                     (task_id, operation, owner_instance, owner_token, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                    params![task_id, operation, owner_instance, owner_token, now],
                )?;
                true
            }
            Some((existing_instance, existing_token))
                if existing_instance == owner_instance && existing_token == owner_token =>
            {
                true
            }
            Some((existing_instance, _))
                if takeover_other_instance && existing_instance != owner_instance =>
            {
                tx.execute(
                    "UPDATE archive_operations
                     SET owner_instance = ?3, owner_token = ?4, updated_at = ?5
                     WHERE task_id = ?1 AND operation = ?2",
                    params![task_id, operation, owner_instance, owner_token, now],
                )?;
                true
            }
            Some(_) => false,
        };
        tx.commit()?;
        Ok(claimed)
    }

    pub fn list_archive_operations(&self) -> Result<Vec<ArchiveOperationEntry>, RegistryError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT task_id, operation, owner_instance, owner_token
             FROM archive_operations ORDER BY created_at ASC, task_id ASC, operation ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(ArchiveOperationEntry {
                task_id: row.get(0)?,
                operation: row.get(1)?,
                owner_instance: row.get(2)?,
                owner_token: row.get(3)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Best-effort/idempotent release used by the archive RAII guard. The owner predicate prevents
    /// a stale guard from deleting a claim that startup recovery has already taken over.
    pub fn release_archive_operation(
        &self,
        task_id: &str,
        operation: &str,
        owner_token: &str,
    ) -> Result<bool, RegistryError> {
        let conn = self.conn()?;
        let changed = conn.execute(
            "DELETE FROM archive_operations
             WHERE task_id = ?1 AND operation = ?2 AND owner_token = ?3",
            params![task_id, operation, owner_token],
        )?;
        Ok(changed == 1)
    }

    pub fn prepare_archive_outbox(
        &self,
        task_id: &str,
        operation: &str,
        records: &[NewArchiveOutboxEntry],
    ) -> Result<(), RegistryError> {
        self.prepare_archive_outbox_inner(task_id, operation, records, None)
    }

    pub fn prepare_archive_outbox_claimed(
        &self,
        task_id: &str,
        operation: &str,
        records: &[NewArchiveOutboxEntry],
        owner_token: &str,
    ) -> Result<(), RegistryError> {
        self.prepare_archive_outbox_inner(task_id, operation, records, Some(owner_token))
    }

    fn prepare_archive_outbox_inner(
        &self,
        task_id: &str,
        operation: &str,
        records: &[NewArchiveOutboxEntry],
        owner_token: Option<&str>,
    ) -> Result<(), RegistryError> {
        let now = now_rfc3339();
        let conn = self.conn()?;
        let tx = conn.unchecked_transaction()?;
        // Resolve the FK target before writing any outbox row.
        let _ = record_by_id(&tx, task_id)?;
        if let Some(owner_token) = owner_token {
            require_archive_claim(&tx, task_id, operation, owner_token)?;
        }
        for record in records {
            let content_bytes = archive_digest_sql_values(record.content_bytes, &record.sha256)?;
            tx.execute(
                "INSERT INTO archive_outbox
                 (task_id, operation, kind, source_path, archived_path, content_bytes, sha256, phase, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'prepared', ?8, ?8)
                 ON CONFLICT(task_id, operation, archived_path) DO UPDATE SET
                    kind = excluded.kind,
                    source_path = excluded.source_path,
                    content_bytes = excluded.content_bytes,
                    sha256 = excluded.sha256,
                    updated_at = excluded.updated_at",
                params![
                    task_id,
                    operation,
                    record.kind,
                    record.source_path,
                    record.archived_path,
                    content_bytes,
                    record.sha256,
                    now
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Commit every prepared artifact row for one operation in the same SQLite transaction. Reap
    /// operations advance the session only after the artifact index is durable.
    pub fn commit_archive_outbox(
        &self,
        task_id: &str,
        operation: &str,
        reap_session: bool,
    ) -> Result<SessionRecord, RegistryError> {
        self.commit_archive_outbox_inner(task_id, operation, reap_session, None)
    }

    pub fn commit_archive_outbox_claimed(
        &self,
        task_id: &str,
        operation: &str,
        reap_session: bool,
        owner_token: &str,
    ) -> Result<SessionRecord, RegistryError> {
        self.commit_archive_outbox_inner(task_id, operation, reap_session, Some(owner_token))
    }

    fn commit_archive_outbox_inner(
        &self,
        task_id: &str,
        operation: &str,
        reap_session: bool,
        owner_token: Option<&str>,
    ) -> Result<SessionRecord, RegistryError> {
        let now = now_rfc3339();
        let conn = self.conn()?;
        let current = record_by_id(&conn, task_id)?;
        if reap_session && !current.state.can_transition_to(SessionState::Reaped) {
            return Err(RegistryError::InvalidTransition {
                id: task_id.to_string(),
                from: current.state,
                to: SessionState::Reaped,
            });
        }
        let tx = conn.unchecked_transaction()?;
        if let Some(owner_token) = owner_token {
            require_archive_claim(&tx, task_id, operation, owner_token)?;
        }
        tx.execute(
            "INSERT OR IGNORE INTO artifacts
             (task_id, kind, source_path, archived_path, content_bytes, sha256, created_at)
             SELECT task_id, kind, source_path, archived_path, content_bytes, sha256, ?3
             FROM archive_outbox WHERE task_id = ?1 AND operation = ?2",
            params![task_id, operation, now],
        )?;
        if reap_session {
            tx.execute(
                "UPDATE sessions SET state = ?2, reaped_at = COALESCE(reaped_at, ?3), updated_at = ?3 WHERE id = ?1",
                params![task_id, SessionState::Reaped.to_string(), now],
            )?;
        }
        tx.execute(
            "UPDATE archive_outbox SET phase = 'committed', updated_at = ?3
             WHERE task_id = ?1 AND operation = ?2",
            params![task_id, operation, now],
        )?;
        let record = record_by_id(&tx, task_id)?;
        #[cfg(test)]
        if self
            .fail_archive_commit_before_commit
            .swap(false, Ordering::SeqCst)
        {
            return Err(RegistryError::InjectedArchiveFailure("outbox"));
        }
        tx.commit()?;
        Ok(record)
    }

    pub fn list_archive_outbox(&self) -> Result<Vec<ArchiveOutboxEntry>, RegistryError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT task_id, operation, kind, source_path, archived_path, content_bytes, sha256, phase
             FROM archive_outbox ORDER BY created_at ASC, task_id ASC, operation ASC, archived_path ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(ArchiveOutboxEntry {
                task_id: row.get(0)?,
                operation: row.get(1)?,
                kind: row.get(2)?,
                source_path: row.get(3)?,
                archived_path: row.get(4)?,
                content_bytes: row.get::<_, i64>(5)?.try_into().map_err(|err| {
                    rusqlite::Error::FromSqlConversionFailure(
                        5,
                        rusqlite::types::Type::Integer,
                        Box::new(err),
                    )
                })?,
                sha256: row.get(6)?,
                phase: row.get(7)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn complete_archive_outbox(
        &self,
        task_id: &str,
        operation: &str,
    ) -> Result<(), RegistryError> {
        self.complete_archive_outbox_inner(task_id, operation, None)
    }

    pub fn complete_archive_outbox_claimed(
        &self,
        task_id: &str,
        operation: &str,
        owner_token: &str,
    ) -> Result<(), RegistryError> {
        self.complete_archive_outbox_inner(task_id, operation, Some(owner_token))
    }

    fn complete_archive_outbox_inner(
        &self,
        task_id: &str,
        operation: &str,
        owner_token: Option<&str>,
    ) -> Result<(), RegistryError> {
        let conn = self.conn()?;
        let tx = conn.unchecked_transaction()?;
        if let Some(owner_token) = owner_token {
            require_archive_claim(&tx, task_id, operation, owner_token)?;
            let pending: i64 = tx.query_row(
                "SELECT COUNT(*) FROM archive_outbox
                 WHERE task_id = ?1 AND operation = ?2 AND phase != 'committed'",
                params![task_id, operation],
                |row| row.get(0),
            )?;
            if pending != 0 {
                return Err(RegistryError::InvalidArchiveDigest(format!(
                    "cannot complete archive operation with {pending} uncommitted outbox row(s)"
                )));
            }
        }
        tx.execute(
            "DELETE FROM archive_outbox
             WHERE task_id = ?1 AND operation = ?2 AND phase = 'committed'",
            params![task_id, operation],
        )?;
        if let Some(owner_token) = owner_token {
            let released = tx.execute(
                "DELETE FROM archive_operations
                 WHERE task_id = ?1 AND operation = ?2 AND owner_token = ?3",
                params![task_id, operation, owner_token],
            )?;
            if released != 1 {
                return Err(RegistryError::ArchiveClaimLost {
                    task_id: task_id.to_string(),
                    operation: operation.to_string(),
                });
            }
        }
        #[cfg(test)]
        if self
            .fail_archive_complete_before_commit
            .swap(false, Ordering::SeqCst)
        {
            return Err(RegistryError::InjectedArchiveFailure("completion"));
        }
        tx.commit()?;
        Ok(())
    }

    /// Test-only: backdate both lifecycle and current-attempt starts so dispatch-health running-age
    /// logic can be exercised without sleeping. NOT compiled into production builds.
    #[cfg(test)]
    pub fn force_started_at_for_test(
        &self,
        id: &str,
        started_at: &str,
    ) -> Result<SessionRecord, RegistryError> {
        {
            let conn = self.conn()?;
            let changed = conn.execute(
                "UPDATE sessions SET started_at = ?2, attempt_started_at = ?2 WHERE id = ?1",
                params![id, started_at],
            )?;
            if changed == 0 {
                return Err(RegistryError::NotFound(id.to_string()));
            }
        }
        self.get(id)
    }

    #[cfg(test)]
    pub fn force_model_alias_for_test(
        &self,
        id: &str,
        model_alias: Option<&str>,
    ) -> Result<(), RegistryError> {
        let conn = self.conn()?;
        let changed = conn.execute(
            "UPDATE sessions SET model_alias = ?2 WHERE id = ?1",
            params![id, model_alias],
        )?;
        if changed == 0 {
            return Err(RegistryError::NotFound(id.to_string()));
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn inject_archive_commit_failure_once(&self) {
        self.fail_archive_commit_before_commit
            .store(true, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub fn inject_archive_complete_failure_once(&self) {
        self.fail_archive_complete_before_commit
            .store(true, Ordering::SeqCst);
    }

    fn init_schema(&self) -> Result<(), RegistryError> {
        let conn = self.conn()?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;",
        )?;
        conn.execute_batch(&sessions_table_sql("sessions", true, true))?;
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_sessions_state_updated ON sessions(state, updated_at);
             CREATE INDEX IF NOT EXISTS idx_sessions_provider_created ON sessions(provider, created_at);
             CREATE TABLE IF NOT EXISTS submission_idempotency (
                 idempotency_key TEXT PRIMARY KEY,
                 request_sha256 TEXT NOT NULL,
                 task_id TEXT NOT NULL UNIQUE,
                 created_at TEXT NOT NULL,
                 FOREIGN KEY(task_id) REFERENCES sessions(id) ON DELETE CASCADE
             );
             CREATE INDEX IF NOT EXISTS idx_submission_idempotency_created
                 ON submission_idempotency(created_at);
             CREATE TABLE IF NOT EXISTS artifacts (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 task_id TEXT NOT NULL,
                 kind TEXT NOT NULL,
                 source_path TEXT NOT NULL,
                 archived_path TEXT NOT NULL,
                 content_bytes INTEGER NOT NULL DEFAULT 0,
                 sha256 TEXT NOT NULL DEFAULT '',
                 created_at TEXT NOT NULL,
                 UNIQUE(task_id, archived_path),
                 FOREIGN KEY(task_id) REFERENCES sessions(id) ON DELETE CASCADE
             );
             CREATE INDEX IF NOT EXISTS idx_artifacts_task ON artifacts(task_id);
             CREATE TABLE IF NOT EXISTS archive_operations (
                 task_id TEXT NOT NULL,
                 operation TEXT NOT NULL,
                 owner_instance TEXT NOT NULL,
                 owner_token TEXT NOT NULL,
                 created_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL,
                 PRIMARY KEY(task_id, operation),
                 FOREIGN KEY(task_id) REFERENCES sessions(id) ON DELETE CASCADE
             );
             CREATE INDEX IF NOT EXISTS idx_archive_operations_owner
                 ON archive_operations(owner_instance, updated_at);
             CREATE TABLE IF NOT EXISTS session_required_apps (
                 task_id TEXT PRIMARY KEY NOT NULL,
                 required_app TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS archive_outbox (
                 task_id TEXT NOT NULL,
                 operation TEXT NOT NULL,
                 kind TEXT NOT NULL,
                 source_path TEXT NOT NULL,
                 archived_path TEXT NOT NULL,
                 content_bytes INTEGER NOT NULL DEFAULT 0,
                 sha256 TEXT NOT NULL DEFAULT '',
                 phase TEXT NOT NULL,
                 created_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL,
                 PRIMARY KEY(task_id, operation, archived_path),
                 FOREIGN KEY(task_id) REFERENCES sessions(id) ON DELETE CASCADE
             );
             CREATE INDEX IF NOT EXISTS idx_archive_outbox_phase
                 ON archive_outbox(phase, created_at);",
        )?;
        ensure_session_column(
            &conn,
            "one_shot",
            "ALTER TABLE sessions ADD COLUMN one_shot INTEGER NOT NULL DEFAULT 1",
        )?;
        ensure_session_column(
            &conn,
            "expects_followup",
            "ALTER TABLE sessions ADD COLUMN expects_followup INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_session_column(
            &conn,
            "tab_state",
            "ALTER TABLE sessions ADD COLUMN tab_state TEXT NOT NULL DEFAULT 'none'",
        )?;
        ensure_session_column(
            &conn,
            "tab_deadline",
            "ALTER TABLE sessions ADD COLUMN tab_deadline TEXT",
        )?;
        ensure_session_column(
            &conn,
            "parent_task_id",
            "ALTER TABLE sessions ADD COLUMN parent_task_id TEXT",
        )?;
        ensure_session_column(
            &conn,
            "conversation_seq",
            "ALTER TABLE sessions ADD COLUMN conversation_seq INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_session_column(
            &conn,
            "intent",
            "ALTER TABLE sessions ADD COLUMN intent TEXT",
        )?;
        ensure_session_column(
            &conn,
            "chatgpt_project",
            "ALTER TABLE sessions ADD COLUMN chatgpt_project TEXT",
        )?;
        ensure_session_column(
            &conn,
            "queue_group_id",
            "ALTER TABLE sessions ADD COLUMN queue_group_id TEXT",
        )?;
        ensure_session_column(
            &conn,
            "not_before",
            "ALTER TABLE sessions ADD COLUMN not_before TEXT",
        )?;
        ensure_session_column(
            &conn,
            "model_attempt",
            "ALTER TABLE sessions ADD COLUMN model_attempt INTEGER NOT NULL DEFAULT 1",
        )?;
        ensure_session_column(
            &conn,
            "retry_mode",
            "ALTER TABLE sessions ADD COLUMN retry_mode TEXT",
        )?;
        ensure_session_column(
            &conn,
            "mini_retry_reconstructable",
            "ALTER TABLE sessions ADD COLUMN mini_retry_reconstructable INTEGER NOT NULL DEFAULT 1",
        )?;
        ensure_session_column(
            &conn,
            "attempt_started_at",
            "ALTER TABLE sessions ADD COLUMN attempt_started_at TEXT",
        )?;
        ensure_session_column(
            &conn,
            "expected_result_role",
            "ALTER TABLE sessions ADD COLUMN expected_result_role TEXT",
        )?;
        ensure_session_column(
            &conn,
            "activity_requirement",
            "ALTER TABLE sessions ADD COLUMN activity_requirement TEXT",
        )?;
        backfill_result_contracts(&conn)?;
        migrate_activity_requirement_constraint(&conn)?;
        ensure_table_column(
            &conn,
            "artifacts",
            "content_bytes",
            "ALTER TABLE artifacts ADD COLUMN content_bytes INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_table_column(
            &conn,
            "artifacts",
            "sha256",
            "ALTER TABLE artifacts ADD COLUMN sha256 TEXT NOT NULL DEFAULT ''",
        )?;
        ensure_table_column(
            &conn,
            "archive_outbox",
            "content_bytes",
            "ALTER TABLE archive_outbox ADD COLUMN content_bytes INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_table_column(
            &conn,
            "archive_outbox",
            "sha256",
            "ALTER TABLE archive_outbox ADD COLUMN sha256 TEXT NOT NULL DEFAULT ''",
        )?;
        // Index is created idempotently above for fresh DBs; a migrated old DB needs it too. Created
        // AFTER the column exists so the migrated path is covered.
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_sessions_parent ON sessions(parent_task_id)",
            [],
        )?;
        // Backfill old direct-child rows deterministically. New rows allocate under the same
        // registry lock in `accept_followup`, so they never share a sequence.
        conn.execute(
            "UPDATE sessions AS child
             SET conversation_seq = (
                 SELECT COUNT(*) FROM sessions AS prior
                 WHERE prior.parent_task_id = child.parent_task_id
                   AND (prior.created_at < child.created_at
                        OR (prior.created_at = child.created_at AND prior.id <= child.id))
             )
             WHERE child.parent_task_id IS NOT NULL AND child.conversation_seq = 0",
            [],
        )?;
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_sessions_conversation ON sessions(parent_task_id, conversation_seq)",
            [],
        )?;
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_sessions_deferred ON sessions(state, not_before)",
            [],
        )?;
        Ok(())
    }

    fn conn(&self) -> Result<MutexGuard<'_, Connection>, RegistryError> {
        match self.conn.lock() {
            Ok(guard) => Ok(guard),
            Err(poisoned) => {
                warn!("registry mutex was poisoned; recovering inner SQLite connection");
                Ok(poisoned.into_inner())
            }
        }
    }
}

fn sessions_table_sql(table: &str, if_not_exists: bool, allow_thinking_evidence: bool) -> String {
    assert!(matches!(
        table,
        "sessions" | "sessions_activity_requirement_v2"
    ));
    let if_not_exists = if if_not_exists { " IF NOT EXISTS" } else { "" };
    let activity_values = if allow_thinking_evidence {
        "'pro-thinking', 'thinking-evidence', 'not-required'"
    } else {
        "'pro-thinking', 'not-required'"
    };
    format!(
        "CREATE TABLE{if_not_exists} {table} (
             id TEXT PRIMARY KEY,
             provider TEXT NOT NULL,
             model_alias TEXT,
             model_id TEXT,
             expected_result_role TEXT NOT NULL DEFAULT 'final'
                 CHECK(expected_result_role IN ('final', 'connector-intermediate')),
             activity_requirement TEXT NOT NULL DEFAULT 'not-required'
                 CHECK(activity_requirement IN ({activity_values})),
             state TEXT NOT NULL,
             prompt TEXT NOT NULL,
             attachments_json TEXT NOT NULL DEFAULT '[]',
             out_dir TEXT,
             one_shot INTEGER NOT NULL DEFAULT 1,
             expects_followup INTEGER NOT NULL DEFAULT 0,
             parent_task_id TEXT,
             conversation_seq INTEGER NOT NULL DEFAULT 0,
             intent TEXT,
             chatgpt_project TEXT,
             queue_group_id TEXT,
             not_before TEXT,
             model_attempt INTEGER NOT NULL DEFAULT 1,
             retry_mode TEXT,
             mini_retry_reconstructable INTEGER NOT NULL DEFAULT 1,
             tab_state TEXT NOT NULL DEFAULT 'none',
             tab_deadline TEXT,
             result_text TEXT,
             error_kind TEXT,
             error_message TEXT,
             created_at TEXT NOT NULL,
             queued_at TEXT NOT NULL,
             started_at TEXT,
             attempt_started_at TEXT,
             completed_at TEXT,
             updated_at TEXT NOT NULL,
             confirmed_at TEXT,
             reaped_at TEXT
         );"
    )
}

fn backfill_result_contracts(conn: &Connection) -> Result<(), RegistryError> {
    let pending = {
        let mut stmt = conn.prepare(
            "SELECT id, provider, model_alias, prompt
             FROM sessions
             WHERE expected_result_role IS NULL OR activity_requirement IS NULL",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    if pending.is_empty() {
        return Ok(());
    }

    let tx = conn.unchecked_transaction()?;
    for (id, provider, model_alias, prompt) in pending {
        let provider = provider.parse::<ProviderKind>().map_err(|error| {
            RegistryError::InvalidResultContract(format!(
                "session {id} has invalid provider while backfilling result contract: {error}"
            ))
        })?;
        let expected = ExpectedResultContract::for_submission_with_prompt(
            provider,
            model_alias.as_deref(),
            &prompt,
        );
        tx.execute(
            "UPDATE sessions
             SET expected_result_role = ?2, activity_requirement = ?3
             WHERE id = ?1",
            params![
                id,
                expected.result_role.to_string(),
                expected.activity_requirement.to_string()
            ],
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn migrate_activity_requirement_constraint(conn: &Connection) -> Result<(), RegistryError> {
    let table_sql: String = conn.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'sessions'",
        [],
        |row| row.get(0),
    )?;
    if table_sql.contains("'thinking-evidence'") {
        return Ok(());
    }

    let schema_objects = {
        let mut stmt = conn.prepare(
            "SELECT sql
             FROM sqlite_master
             WHERE tbl_name = 'sessions'
               AND type IN ('index', 'trigger')
               AND sql IS NOT NULL
             ORDER BY type, name",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    let foreign_keys_enabled: i64 = conn.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
    if foreign_keys_enabled != 0 {
        conn.execute_batch("PRAGMA foreign_keys = OFF;")?;
    }

    let migration_result = (|| -> Result<(), RegistryError> {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch("DROP TABLE IF EXISTS sessions_activity_requirement_v2;")?;
        tx.execute_batch(&sessions_table_sql(
            "sessions_activity_requirement_v2",
            false,
            true,
        ))?;
        tx.execute_batch(&format!(
            "INSERT INTO sessions_activity_requirement_v2 ({SESSION_COPY_COLUMNS})
             SELECT {SESSION_COPY_COLUMNS} FROM sessions;
             DROP TABLE sessions;
             ALTER TABLE sessions_activity_requirement_v2 RENAME TO sessions;"
        ))?;
        for sql in &schema_objects {
            tx.execute_batch(sql)?;
        }
        tx.commit()?;
        Ok(())
    })();

    let restore_result = if foreign_keys_enabled != 0 {
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .map_err(RegistryError::from)
    } else {
        Ok(())
    };
    if let Err(error) = migration_result {
        if let Err(restore_error) = restore_result {
            warn!(%restore_error, "failed to restore SQLite foreign-key enforcement after registry migration error");
        }
        return Err(error);
    }
    restore_result?;

    let violation = conn
        .query_row("PRAGMA foreign_key_check", [], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?))
        })
        .optional()?;
    if let Some((table, rowid)) = violation {
        return Err(RegistryError::SchemaMigration(format!(
            "foreign-key violation after sessions rebuild: table={table}, rowid={rowid:?}"
        )));
    }
    Ok(())
}

fn configure_connection(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")?;
    Ok(())
}

fn ensure_session_column(
    conn: &Connection,
    column: &str,
    alter_sql: &str,
) -> Result<(), rusqlite::Error> {
    let mut stmt = conn.prepare("PRAGMA table_info(sessions)")?;
    let columns = stmt.query_map([], |row| row.get::<_, String>(1))?;
    for existing in columns {
        if existing? == column {
            return Ok(());
        }
    }
    conn.execute(alter_sql, [])?;
    Ok(())
}

fn ensure_table_column(
    conn: &Connection,
    table: &str,
    column: &str,
    alter_sql: &str,
) -> Result<(), rusqlite::Error> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let columns = stmt.query_map([], |row| row.get::<_, String>(1))?;
    for existing in columns {
        if existing? == column {
            return Ok(());
        }
    }
    conn.execute(alter_sql, [])?;
    Ok(())
}

fn archive_digest_sql_values(content_bytes: u64, sha256: &str) -> Result<i64, RegistryError> {
    if sha256.len() != 64
        || !sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(RegistryError::InvalidArchiveDigest(
            "sha256 must be 64 lowercase hexadecimal characters".to_string(),
        ));
    }
    i64::try_from(content_bytes).map_err(|_| {
        RegistryError::InvalidArchiveDigest(
            "content byte count exceeds SQLite integer range".to_string(),
        )
    })
}

fn require_archive_claim(
    conn: &Connection,
    task_id: &str,
    operation: &str,
    owner_token: &str,
) -> Result<(), RegistryError> {
    let owned = conn
        .query_row(
            "SELECT 1 FROM archive_operations
             WHERE task_id = ?1 AND operation = ?2 AND owner_token = ?3",
            params![task_id, operation, owner_token],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if owned {
        Ok(())
    } else {
        Err(RegistryError::ArchiveClaimLost {
            task_id: task_id.to_string(),
            operation: operation.to_string(),
        })
    }
}

fn read_records<P: rusqlite::Params>(
    stmt: &mut rusqlite::Statement<'_>,
    params: P,
) -> Result<Vec<SessionRecord>, RegistryError> {
    let mut rows = stmt.query(params)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(record_from_row(row)?);
    }
    Ok(out)
}

fn insert_session_row(
    conn: &Connection,
    id: &str,
    new_session: &NewSession,
    now: &str,
) -> Result<(), RegistryError> {
    let attachments_json = serde_json::to_string(&new_session.attachments)?;
    let expected = ExpectedResultContract::for_submission_with_prompt(
        new_session.provider,
        new_session.model_alias.as_deref(),
        &new_session.prompt,
    );
    conn.execute(
        "INSERT INTO sessions (
                id, provider, model_alias, model_id, expected_result_role,
                activity_requirement, state, prompt, attachments_json,
                out_dir, one_shot, expects_followup, parent_task_id, tab_state, tab_deadline,
                result_text, error_kind, error_message, created_at, queued_at,
                started_at, completed_at, updated_at, confirmed_at, reaped_at
            ) VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6, ?7, ?8, NULL, ?9, ?10, ?11, ?12, NULL, NULL, NULL, NULL, ?13, ?14, NULL, NULL, ?15, NULL, NULL)",
        params![
            id,
            new_session.provider.to_string(),
            new_session.model_alias.as_deref(),
            expected.result_role.to_string(),
            expected.activity_requirement.to_string(),
            SessionState::Queued.to_string(),
            new_session.prompt.as_str(),
            attachments_json,
            new_session.one_shot,
            new_session.expects_followup,
            new_session.parent_task_id.as_deref(),
            TabState::None.to_string(),
            now,
            now,
            now,
        ],
    )?;
    Ok(())
}

/// Stage M — return the id of the FIRST active (queued/running/deferred/cancelling) follow-up child of
/// `parent_id`, or
/// `None`. Uses an EXISTING connection so `accept_followup` can check-and-insert under one lock. The
/// query is parameterized by the active-state strings so the single-driver lease can never miss a
/// concurrently-inserted child (the caller runs this under the same lock as the insert).
fn active_followup_child_id(
    conn: &Connection,
    parent_id: &str,
) -> Result<Option<String>, RegistryError> {
    let queued = ACTIVE_FOLLOWUP_STATES[0].to_string();
    let running = ACTIVE_FOLLOWUP_STATES[1].to_string();
    let deferred = ACTIVE_FOLLOWUP_STATES[2].to_string();
    let cancelling = ACTIVE_FOLLOWUP_STATES[3].to_string();
    let mut stmt = conn.prepare(
        "SELECT id FROM sessions WHERE parent_task_id = ?1 AND state IN (?2, ?3, ?4, ?5) ORDER BY created_at ASC LIMIT 1",
    )?;
    match stmt.query_row(
        params![parent_id, queued, running, deferred, cancelling],
        |row| row.get::<_, String>(0),
    ) {
        Ok(id) => Ok(Some(id)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Read one full `SessionRecord` by id using an EXISTING connection (so callers that already hold the
/// `conn` mutex — e.g. `transition_and_fetch` — can check-and-read under a single lock acquisition).
fn record_by_id(conn: &Connection, id: &str) -> Result<SessionRecord, RegistryError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {SELECT_COLUMNS} FROM sessions WHERE id = ?1"
    ))?;
    match stmt.query_row(params![id], record_from_row) {
        Ok(record) => Ok(record),
        Err(rusqlite::Error::QueryReturnedNoRows) => Err(RegistryError::NotFound(id.to_string())),
        Err(err) => Err(err.into()),
    }
}

fn session_exists(conn: &Connection, id: &str) -> Result<bool, RegistryError> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)",
        params![id],
        |row| row.get(0),
    )
    .map_err(RegistryError::from)
}

fn record_from_row(row: &Row<'_>) -> rusqlite::Result<SessionRecord> {
    let provider_raw: String = row.get("provider")?;
    let state_raw: String = row.get("state")?;
    let tab_state_raw: String = row.get("tab_state")?;
    let attachments_json: String = row.get("attachments_json")?;
    let provider = provider_raw
        .parse::<ProviderKind>()
        .map_err(conversion_error)?;
    let state = state_raw
        .parse::<SessionState>()
        .map_err(conversion_error)?;
    let tab_state = tab_state_raw
        .parse::<TabState>()
        .map_err(conversion_error)?;
    let attachments = serde_json::from_str::<Vec<String>>(&attachments_json)
        .map_err(|err| rusqlite::Error::FromSqlConversionFailure(0, Type::Text, Box::new(err)))?;
    Ok(SessionRecord {
        id: row.get("id")?,
        provider,
        model_alias: row.get("model_alias")?,
        model_id: row.get("model_id")?,
        state,
        prompt: row.get("prompt")?,
        attachments,
        out_dir: row.get("out_dir")?,
        one_shot: row.get("one_shot")?,
        expects_followup: row.get("expects_followup")?,
        parent_task_id: row.get("parent_task_id")?,
        conversation_seq: row.get::<_, i64>("conversation_seq")?.max(0) as u64,
        intent: row.get("intent")?,
        queue_group_id: row.get("queue_group_id")?,
        not_before: row.get("not_before")?,
        model_attempt: row.get("model_attempt")?,
        retry_mode: row.get("retry_mode")?,
        mini_retry_reconstructable: row.get("mini_retry_reconstructable")?,
        tab_state,
        tab_deadline: row.get("tab_deadline")?,
        result_text: row.get("result_text")?,
        error_kind: row.get("error_kind")?,
        error_message: row.get("error_message")?,
        created_at: row.get("created_at")?,
        queued_at: row.get("queued_at")?,
        started_at: row.get("started_at")?,
        attempt_started_at: row.get("attempt_started_at")?,
        completed_at: row.get("completed_at")?,
        updated_at: row.get("updated_at")?,
        confirmed_at: row.get("confirmed_at")?,
        reaped_at: row.get("reaped_at")?,
    })
}

fn conversion_error(message: String) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        0,
        Type::Text,
        Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            message,
        )),
    )
}

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

#[cfg(test)]
mod tests {
    use super::{
        FollowupReject, IdempotentSessionCreate, NewSession, RecoveryCursor, Registry,
        RegistryError, TabReclaimClaim,
    };
    use crate::provider::ProviderKind;
    use crate::session::{ActivityRequirement, ResultRole, SessionState, TabState};
    use rusqlite::{params, Connection};
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// R3-1: `create_session_with_id` must be all-or-nothing. A read-back failure AFTER the
    /// INSERT (simulated here by an AFTER-INSERT trigger that corrupts the row into an invalid
    /// state the deserializer rejects) must return Err AND leave no durable queued row behind —
    /// otherwise the enforce accept path rolls back the workflow but a ghost task persists.
    #[test]
    fn create_session_with_id_rolls_back_if_readback_fails_after_insert() {
        let registry = Registry::in_memory().unwrap();
        {
            let conn = registry.conn().unwrap();
            conn.execute_batch(
                "CREATE TRIGGER corrupt_session_after_insert
                 AFTER INSERT ON sessions
                 WHEN NEW.id = 'task-corrupt'
                 BEGIN
                     UPDATE sessions SET state = 'not-a-valid-session-state'
                     WHERE id = NEW.id;
                 END;",
            )
            .unwrap();
        }

        let result = registry.create_session_with_id(
            "task-corrupt".to_string(),
            NewSession {
                provider: ProviderKind::Nvidia,
                model_alias: None,
                prompt: "x".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            },
        );
        assert!(
            result.is_err(),
            "a corrupted read-back must make create_session_with_id return an error"
        );

        let count: i64 = {
            let conn = registry.conn().unwrap();
            conn.query_row(
                "SELECT COUNT(*) FROM sessions WHERE id = ?1",
                params!["task-corrupt"],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        };
        assert_eq!(
            count, 0,
            "a failed create_session_with_id must not leave an unspawned queued row"
        );
    }

    #[test]
    fn idempotent_session_create_replays_exact_request_and_rejects_key_reuse() {
        let registry = Registry::in_memory().unwrap();
        let new_session = |prompt: &str| NewSession {
            provider: ProviderKind::Chatgpt,
            model_alias: Some("chatgpt-pro".to_string()),
            prompt: prompt.to_string(),
            attachments: vec!["/tmp/input.txt".to_string()],
            one_shot: true,
            expects_followup: false,
            parent_task_id: None,
        };

        let created = registry
            .create_session_idempotent(
                "gateway-abc",
                "sha-a",
                Some("ask"),
                true,
                new_session("same request"),
            )
            .unwrap();
        let created = match created {
            IdempotentSessionCreate::Created(record) => record,
            IdempotentSessionCreate::Existing(_) => panic!("first use must create"),
        };
        let replay = registry
            .create_session_idempotent(
                "gateway-abc",
                "sha-a",
                Some("ask"),
                true,
                new_session("same request"),
            )
            .unwrap();
        let replay = match replay {
            IdempotentSessionCreate::Existing(record) => record,
            IdempotentSessionCreate::Created(_) => panic!("replay must return existing"),
        };
        assert_eq!(created.id, replay.id);
        assert_eq!(replay.intent.as_deref(), Some("ask"));
        assert_eq!(replay.queue_group_id.as_deref(), Some(replay.id.as_str()));

        let count: i64 = registry
            .conn()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1, "an exact replay must not create another session");

        let conflict = registry.create_session_idempotent(
            "gateway-abc",
            "sha-b",
            Some("ask"),
            true,
            new_session("different request"),
        );
        assert!(matches!(conflict, Err(RegistryError::IdempotencyConflict)));
    }

    #[test]
    fn idempotent_session_recovery_is_read_only_and_digest_bound() {
        let registry = Registry::in_memory().unwrap();
        let created = registry
            .create_session_idempotent(
                "gateway-recovery-000000000001",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                Some("ask"),
                true,
                NewSession {
                    provider: ProviderKind::Chatgpt,
                    model_alias: Some("chatgpt-pro".to_string()),
                    prompt: "recover me".to_string(),
                    attachments: vec![],
                    one_shot: true,
                    expects_followup: false,
                    parent_task_id: None,
                },
            )
            .unwrap();
        let created = match created {
            IdempotentSessionCreate::Created(record) => record,
            IdempotentSessionCreate::Existing(_) => panic!("first use must create"),
        };

        let recovered = registry
            .recover_idempotent_session(
                "gateway-recovery-000000000001",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            )
            .unwrap();
        assert_eq!(recovered.id, created.id);
        assert!(matches!(
            registry.recover_idempotent_session(
                "gateway-recovery-000000000001",
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            ),
            Err(RegistryError::IdempotencyConflict)
        ));
        assert!(matches!(
            registry.recover_idempotent_session(
                "gateway-recovery-missing-0001",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ),
            Err(RegistryError::NotFound(_))
        ));

        let count: i64 = registry
            .conn()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1, "recovery must never create a second session");
    }

    /// Stage M test helper: create a web (chatgpt) session, drive it Running -> tab Open (kept-open) ->
    /// Done, so it is a valid follow-up PARENT (web provider + tab_state Open). Returns the parent id.
    fn make_kept_open_web_parent(registry: &Registry) -> String {
        let parent = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: None,
                prompt: "parent".to_string(),
                attachments: vec![],
                one_shot: false,
                expects_followup: true,
                parent_task_id: None,
            })
            .unwrap();
        registry.mark_running(&parent.id).unwrap();
        registry
            .mark_tab_open(&parent.id, Some("2026-06-19T05:13:00Z".to_string()))
            .unwrap();
        registry
            .mark_done(&parent.id, None, "parent answer".to_string(), None)
            .unwrap();
        // mark_done refreshes the deadline but leaves tab_state Open for a followup-expecting parent.
        assert_eq!(
            registry.get(&parent.id).unwrap().tab_state,
            TabState::Open,
            "parent must be a kept-open tab to be a follow-up parent"
        );
        parent.id
    }

    fn followup_child(parent_id: &str) -> NewSession {
        NewSession {
            provider: ProviderKind::Chatgpt,
            model_alias: None,
            prompt: format!("follow-up for {parent_id}"),
            attachments: vec![],
            one_shot: false,
            expects_followup: true,
            parent_task_id: Some(parent_id.to_string()),
        }
    }

    #[test]
    fn followup_reuses_parent_kept_open_tab_and_extends_deadline() {
        // Stage M happy path: a follow-up against a kept-open web parent is accepted atomically, links
        // to the parent, starts Queued (ready to drive the parent tab), and pushes the parent's tab
        // deadline forward so a sweep won't reclaim the in-use tab.
        let registry = Registry::in_memory().unwrap();
        let parent_id = make_kept_open_web_parent(&registry);

        let mut followup = followup_child(&parent_id);
        followup.model_alias = Some("chatgpt-pro".to_string());
        let child = registry
            .accept_followup(&parent_id, followup, "2026-06-19T09:13:00Z")
            .unwrap();
        assert_eq!(child.state, SessionState::Queued);
        assert_eq!(child.parent_task_id.as_deref(), Some(parent_id.as_str()));
        assert!(child.id != parent_id, "follow-up is a NEW session record");
        assert_eq!(
            registry.expected_result_contract(&child.id).unwrap(),
            super::ExpectedResultContract {
                result_role: ResultRole::Final,
                activity_requirement: ActivityRequirement::ProThinking,
            },
            "a Pro follow-up must persist the same result contract as a root Pro task"
        );

        // Parent deadline was extended by the atomic accept.
        let parent = registry.get(&parent_id).unwrap();
        assert_eq!(parent.tab_deadline.as_deref(), Some("2026-06-19T09:13:00Z"));
        assert_eq!(parent.tab_state, TabState::Open);

        // The lease is held while the child is non-terminal.
        assert!(registry.has_active_followup_child(&parent_id).unwrap());
    }

    #[test]
    fn idempotent_followup_replay_returns_its_child_before_lease_check() {
        let registry = Registry::in_memory().unwrap();
        let parent_id = make_kept_open_web_parent(&registry);
        let key = "client-turn-followup-0000000001";
        let digest = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

        let first = registry
            .accept_followup_idempotent(
                &parent_id,
                key,
                digest,
                followup_child(&parent_id),
                "2026-06-19T09:13:00Z",
            )
            .unwrap();
        let first = match first {
            IdempotentSessionCreate::Created(record) => record,
            IdempotentSessionCreate::Existing(_) => panic!("first turn use must create"),
        };
        assert!(registry.has_active_followup_child(&parent_id).unwrap());

        let replay = registry
            .accept_followup_idempotent(
                &parent_id,
                key,
                digest,
                followup_child(&parent_id),
                "2026-06-19T10:13:00Z",
            )
            .unwrap();
        let replay = match replay {
            IdempotentSessionCreate::Existing(record) => record,
            IdempotentSessionCreate::Created(_) => panic!("replay must not create another child"),
        };
        assert_eq!(replay.id, first.id);
        assert_eq!(replay.conversation_seq, first.conversation_seq);

        let child_count: i64 = registry
            .conn()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE parent_task_id = ?1",
                params![parent_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(child_count, 1);
        assert_eq!(
            registry.get(&parent_id).unwrap().tab_deadline.as_deref(),
            Some("2026-06-19T09:13:00Z"),
            "an exact replay must not mutate the parent lease again"
        );

        assert!(matches!(
            registry.accept_followup_idempotent(
                &parent_id,
                key,
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                followup_child(&parent_id),
                "2026-06-19T11:13:00Z",
            ),
            Err(RegistryError::IdempotencyConflict)
        ));
        let recovered = registry
            .recover_idempotent_session(key, digest)
            .expect("every logical turn is recoverable through the common lookup");
        assert_eq!(recovered.id, first.id);
    }

    #[test]
    fn two_concurrent_followups_only_one_acquires_the_lease() {
        // CONCURRENCY (review requirement): active_web can be >1, so two follow-ups for one parent
        // could each acquire a LANE permit and try to drive the same tab. The per-parent single-driver
        // lease (existence of a non-terminal child) must let only ONE in; the second is rejected.
        let registry = Registry::in_memory().unwrap();
        let parent_id = make_kept_open_web_parent(&registry);

        let first = registry
            .accept_followup(
                &parent_id,
                followup_child(&parent_id),
                "2026-06-19T09:13:00Z",
            )
            .unwrap();
        assert_eq!(first.state, SessionState::Queued);

        // Second concurrent follow-up for the SAME parent loses the lease.
        let second = registry.accept_followup(
            &parent_id,
            followup_child(&parent_id),
            "2026-06-19T10:13:00Z",
        );
        match second {
            Err(RegistryError::FollowupRejected(FollowupReject::LeaseHeld(p, held))) => {
                assert_eq!(p, parent_id);
                assert_eq!(held, first.id, "the held lease names the in-flight child");
            }
            other => panic!("expected LeaseHeld rejection, got {other:?}"),
        }

        // Exactly one child exists for the parent.
        let children = registry
            .list(100, None, Some(SessionState::Queued))
            .unwrap()
            .into_iter()
            .filter(|s| s.parent_task_id.as_deref() == Some(parent_id.as_str()))
            .count();
        assert_eq!(
            children, 1,
            "only one follow-up child may exist concurrently"
        );

        // Once the first child terminalizes, the lease releases and a NEW follow-up is accepted.
        registry
            .mark_running(&first.id)
            .and_then(|_| registry.mark_done(&first.id, None, "child answer".to_string(), None))
            .unwrap();
        assert!(!registry.has_active_followup_child(&parent_id).unwrap());
        let third = registry
            .accept_followup(
                &parent_id,
                followup_child(&parent_id),
                "2026-06-19T11:13:00Z",
            )
            .unwrap();
        assert_eq!(third.state, SessionState::Queued);
    }

    #[test]
    fn followup_sequence_reconstructs_root_and_every_preceding_turn() {
        let registry = Registry::in_memory().unwrap();
        let parent_id = make_kept_open_web_parent(&registry);
        let first = registry
            .accept_followup(
                &parent_id,
                NewSession {
                    prompt: "first follow-up".to_string(),
                    ..followup_child(&parent_id)
                },
                "2026-06-19T09:13:00Z",
            )
            .unwrap();
        assert_eq!(first.conversation_seq, 1);
        registry.mark_running(&first.id).unwrap();
        registry
            .mark_done(&first.id, None, "first answer".to_string(), None)
            .unwrap();
        let second = registry
            .accept_followup(
                &parent_id,
                NewSession {
                    prompt: "second follow-up".to_string(),
                    ..followup_child(&parent_id)
                },
                "2026-06-19T10:13:00Z",
            )
            .unwrap();
        assert_eq!(second.conversation_seq, 2);

        let turns = registry.conversation_turns_before(&second.id).unwrap();
        assert_eq!(
            turns
                .iter()
                .map(|turn| turn.id.as_str())
                .collect::<Vec<_>>(),
            vec![parent_id.as_str(), first.id.as_str()]
        );
        assert_eq!(turns[0].result_text.as_deref(), Some("parent answer"));
        assert_eq!(turns[1].prompt, "first follow-up");
        assert_eq!(turns[1].result_text.as_deref(), Some("first answer"));
    }

    #[test]
    fn followup_rejected_when_parent_missing_not_web_or_tab_not_reusable() {
        let registry = Registry::in_memory().unwrap();

        // Missing parent.
        let missing = registry.accept_followup(
            "task-nope",
            followup_child("task-nope"),
            "2026-06-19T09:13:00Z",
        );
        assert!(matches!(
            missing,
            Err(RegistryError::FollowupRejected(
                FollowupReject::ParentNotFound(_)
            ))
        ));

        // Non-web parent (nvidia has no browser tab to reuse).
        let nvidia = registry
            .create_session(NewSession {
                provider: ProviderKind::Nvidia,
                model_alias: None,
                prompt: "nv".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        let not_web = registry.accept_followup(
            &nvidia.id,
            followup_child(&nvidia.id),
            "2026-06-19T09:13:00Z",
        );
        assert!(matches!(
            not_web,
            Err(RegistryError::FollowupRejected(
                FollowupReject::ParentNotWeb(_)
            ))
        ));

        // Web parent whose tab was already reclaimed (not reusable).
        let parent_id = make_kept_open_web_parent(&registry);
        registry
            .set_tab_state(&parent_id, TabState::Reclaimed)
            .unwrap();
        let not_reusable = registry.accept_followup(
            &parent_id,
            followup_child(&parent_id),
            "2026-06-19T09:13:00Z",
        );
        match not_reusable {
            Err(RegistryError::FollowupRejected(FollowupReject::ParentTabNotReusable(p, st))) => {
                assert_eq!(p, parent_id);
                assert_eq!(st, TabState::Reclaimed);
            }
            other => panic!("expected ParentTabNotReusable, got {other:?}"),
        }
    }

    /// Review fix (finding 3): a web parent's tab is marked Open EARLY (a crash-recovery deadline
    /// safety-net) while it is still Running and actively driving the browser. accept_followup must
    /// require a SETTLED parent (Done/Confirmed), not merely tab_state==Open — else parent and child
    /// would drive the same tab concurrently when the web lane capacity is > 1.
    #[test]
    fn followup_rejected_when_parent_is_running_not_settled() {
        let registry = Registry::in_memory().unwrap();
        let parent = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: None,
                prompt: "parent".to_string(),
                attachments: vec![],
                one_shot: false,
                expects_followup: true,
                parent_task_id: None,
            })
            .unwrap();
        registry.mark_running(&parent.id).unwrap();
        registry
            .mark_tab_open(&parent.id, Some("2026-06-19T05:13:00Z".to_string()))
            .unwrap();
        let running_parent = registry.get(&parent.id).unwrap();
        assert_eq!(running_parent.state, SessionState::Running);
        assert_eq!(
            running_parent.tab_state,
            TabState::Open,
            "the tab is Open early as a safety-net while the parent still runs"
        );

        let rejected = registry.accept_followup(
            &parent.id,
            followup_child(&parent.id),
            "2026-06-19T09:13:00Z",
        );
        match rejected {
            Err(RegistryError::FollowupRejected(FollowupReject::ParentNotSettled(p, st))) => {
                assert_eq!(p, parent.id);
                assert_eq!(st, SessionState::Running);
            }
            other => panic!("expected ParentNotSettled, got {other:?}"),
        }
        // Critically, NO phantom child row was created by the rejected accept.
        assert!(!registry.has_active_followup_child(&parent.id).unwrap());
    }

    #[test]
    fn confirmed_error_parent_is_not_reusable_terminal_success() {
        let registry = Registry::in_memory().unwrap();
        let parent = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: None,
                prompt: "parent".to_string(),
                attachments: vec![],
                one_shot: false,
                expects_followup: true,
                parent_task_id: None,
            })
            .unwrap();
        registry.mark_running(&parent.id).unwrap();
        registry
            .mark_tab_open(&parent.id, Some("2099-01-01T00:00:00Z".to_string()))
            .unwrap();
        registry
            .mark_error(&parent.id, "runner_timeout", "timed out".to_string())
            .unwrap();
        registry.mark_confirmed(&parent.id).unwrap();

        assert!(matches!(
            registry.accept_followup(
                &parent.id,
                followup_child(&parent.id),
                "2099-01-02T00:00:00Z",
            ),
            Err(RegistryError::FollowupRejected(
                FollowupReject::ParentNotSettled(_, SessionState::Confirmed)
            ))
        ));
        assert!(matches!(
            registry
                .extend_reusable_root_tab_deadline(&parent.id, "2099-01-02T00:00:00Z".to_string(),),
            Err(RegistryError::TabHoldRejected(_))
        ));
    }

    /// Review round-2 fix (tab-aliasing blocker): a follow-up's `opened-tab.json` records the ROOT's
    /// nonce, so a grand-child follow-up against a follow-up would alias the same physical tab under a
    /// different owner row and the root's reclaim could close the tab out from under it. accept_followup
    /// rejects a parent that is itself a follow-up — every follow-up must reference the ROOT.
    #[test]
    fn followup_rejected_when_parent_is_itself_a_followup() {
        let registry = Registry::in_memory().unwrap();
        let root_id = make_kept_open_web_parent(&registry);
        // C is a valid direct follow-up of the root.
        let child = registry
            .accept_followup(&root_id, followup_child(&root_id), "2026-06-19T09:13:00Z")
            .unwrap();
        assert_eq!(child.parent_task_id.as_deref(), Some(root_id.as_str()));

        // A grand-child follow-up that names C (itself a follow-up) as parent is rejected.
        let grandchild =
            registry.accept_followup(&child.id, followup_child(&child.id), "2026-06-19T10:13:00Z");
        match grandchild {
            Err(RegistryError::FollowupRejected(FollowupReject::ParentIsFollowup(p))) => {
                assert_eq!(p, child.id);
            }
            other => panic!("expected ParentIsFollowup, got {other:?}"),
        }
        // No grand-child row leaked under C.
        assert!(!registry.has_active_followup_child(&child.id).unwrap());
    }

    /// Review round-2 fix (provider validation): a follow-up must use the parent's provider, else it
    /// would take the lease + extend the deadline but never flow through the web-tab-reuse path.
    #[test]
    fn followup_rejected_when_child_provider_mismatches_parent() {
        let registry = Registry::in_memory().unwrap();
        let parent_id = make_kept_open_web_parent(&registry); // chatgpt parent
        let mismatched = NewSession {
            provider: ProviderKind::Nvidia,
            model_alias: None,
            prompt: "nv follow-up".to_string(),
            attachments: vec![],
            one_shot: false,
            expects_followup: true,
            parent_task_id: Some(parent_id.clone()),
        };
        match registry.accept_followup(&parent_id, mismatched, "2026-06-19T09:13:00Z") {
            Err(RegistryError::FollowupRejected(FollowupReject::ProviderMismatch(
                p,
                parent_provider,
                child_provider,
            ))) => {
                assert_eq!(p, parent_id);
                assert_eq!(parent_provider, ProviderKind::Chatgpt);
                assert_eq!(child_provider, ProviderKind::Nvidia);
            }
            other => panic!("expected ProviderMismatch, got {other:?}"),
        }
        assert!(!registry.has_active_followup_child(&parent_id).unwrap());
    }

    /// Review fix (findings 1 & 2): the atomic close-claim closes the select→recheck→async-close TOCTOU.
    /// The reaper used to check active children and THEN await the browser close; a follow-up accepted in
    /// that gap got its tab closed underneath it. begin_tab_reclaim re-checks AND flips Open->Reclaiming
    /// in one critical section, and accept_followup requires Open, so a claimed tab rejects a racing
    /// accept.
    #[test]
    fn begin_tab_reclaim_claims_open_tab_and_blocks_a_concurrent_followup_accept() {
        let registry = Registry::in_memory().unwrap();
        let parent_id = make_kept_open_web_parent(&registry);

        match registry.begin_tab_reclaim(&parent_id, |_| None).unwrap() {
            TabReclaimClaim::Claimed(record) => {
                assert_eq!(record.tab_state, TabState::Reclaiming);
            }
            other => panic!("expected Claimed, got {other:?}"),
        }

        // A follow-up that races in AFTER the claim is rejected: the tab is no longer Open.
        let raced = registry.accept_followup(
            &parent_id,
            followup_child(&parent_id),
            "2026-06-19T09:13:00Z",
        );
        match raced {
            Err(RegistryError::FollowupRejected(FollowupReject::ParentTabNotReusable(p, st))) => {
                assert_eq!(p, parent_id);
                assert_eq!(st, TabState::Reclaiming);
            }
            other => panic!("expected ParentTabNotReusable(Reclaiming), got {other:?}"),
        }
    }

    /// The mirror image: if a follow-up was accepted FIRST, the reaper's claim must DEFER (not flip),
    /// leaving the tab Open so the in-flight follow-up keeps driving it.
    #[test]
    fn begin_tab_reclaim_defers_when_a_followup_is_in_progress_and_leaves_tab_open() {
        let registry = Registry::in_memory().unwrap();
        let parent_id = make_kept_open_web_parent(&registry);
        let child = registry
            .accept_followup(
                &parent_id,
                followup_child(&parent_id),
                "2026-06-19T09:13:00Z",
            )
            .unwrap();

        match registry.begin_tab_reclaim(&parent_id, |_| None).unwrap() {
            TabReclaimClaim::Blocked { record, reason } => {
                assert_eq!(
                    record.tab_state,
                    TabState::Open,
                    "the tab stays Open when the claim defers to an active follow-up"
                );
                assert!(
                    reason.contains(&child.id),
                    "the defer reason names the active follow-up child"
                );
            }
            other => panic!("expected Blocked, got {other:?}"),
        }
    }

    /// begin_tab_reclaim must NEVER flip a still-Running parent's tab (that would orphan an active run):
    /// it returns NoOpenTab and leaves the tab untouched.
    #[test]
    fn begin_tab_reclaim_is_noop_for_a_still_running_parent() {
        let registry = Registry::in_memory().unwrap();
        let parent = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: None,
                prompt: "parent".to_string(),
                attachments: vec![],
                one_shot: false,
                expects_followup: true,
                parent_task_id: None,
            })
            .unwrap();
        registry.mark_running(&parent.id).unwrap();
        registry
            .mark_tab_open(&parent.id, Some("2026-06-19T05:13:00Z".to_string()))
            .unwrap();

        assert!(matches!(
            registry.begin_tab_reclaim(&parent.id, |_| None).unwrap(),
            TabReclaimClaim::NoOpenTab(_)
        ));
        assert_eq!(
            registry.get(&parent.id).unwrap().tab_state,
            TabState::Open,
            "a running parent's tab is left untouched"
        );
    }

    #[test]
    fn terminal_audit_is_exactly_once_even_on_idempotent_remark() {
        // The K terminal-audit invariant: a terminal transition writes EXACTLY ONE audit line. The
        // state machine permits an idempotent self-transition (Done->Done), which must return Ok but
        // NOT re-fire the audit; an invalid terminal OVERWRITE (Done->Error) is rejected and writes
        // nothing. transition_and_fetch computes `was_real = prev != next` under the SAME lock as the
        // check+update, so this exactly-once property holds under concurrent same-task callers too
        // (only the first sees a non-terminal predecessor). (review fix)
        let scratch = std::env::temp_dir().join(format!(
            "webai-dispatch-audit-once-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).unwrap();
        let log_path = scratch.join("webai-dispatch-audit.log");
        let _ = std::fs::remove_file(&log_path);
        let audit = crate::audit::AuditLog::at_for_test(log_path.clone());

        let registry = Registry::in_memory_with_audit(audit).unwrap();
        let created = registry
            .create_session(NewSession {
                provider: ProviderKind::Nvidia,
                model_alias: None,
                prompt: "x".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        registry.mark_running(&created.id).unwrap();

        let terminal_lines = || {
            std::fs::read_to_string(&log_path)
                .map(|c| c.lines().filter(|l| l.contains("event=terminal")).count())
                .unwrap_or(0)
        };

        // Real transition Running->Done: exactly one terminal line.
        registry
            .mark_done(&created.id, None, "a".to_string(), None)
            .unwrap();
        assert_eq!(
            terminal_lines(),
            1,
            "first terminalization writes exactly one terminal audit line"
        );

        // Idempotent re-mark Done->Done: returns Ok but must NOT write a second line.
        registry
            .mark_done(&created.id, None, "b".to_string(), None)
            .unwrap();
        assert_eq!(
            terminal_lines(),
            1,
            "an idempotent Done->Done re-mark must NOT write a second terminal line"
        );
        assert_eq!(
            registry.get(&created.id).unwrap().result_text.as_deref(),
            Some("a"),
            "the first accepted terminal payload is immutable"
        );

        // Invalid terminal overwrite Done->Error: rejected, writes nothing.
        assert!(matches!(
            registry.mark_error(&created.id, "k", "m".to_string()),
            Err(RegistryError::InvalidTransition { .. })
        ));
        assert_eq!(
            terminal_lines(),
            1,
            "Done->Error is rejected and writes no audit line"
        );
        assert_eq!(registry.get(&created.id).unwrap().state, SessionState::Done);

        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn terminal_transition_failure_rolls_back_and_retry_commits_once() {
        let registry = Registry::in_memory().unwrap();
        let created = registry
            .create_session(NewSession {
                provider: ProviderKind::Nvidia,
                model_alias: None,
                prompt: "x".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        registry.mark_running(&created.id).unwrap();
        registry.inject_transition_failure_before_commit();

        assert!(matches!(
            registry.mark_done_with_outcome(
                &created.id,
                Some("model-a".to_string()),
                "first payload".to_string(),
                Some("/tmp/run-a".to_string()),
            ),
            Err(RegistryError::InjectedTransitionFailure)
        ));
        let rolled_back = registry.get(&created.id).unwrap();
        assert_eq!(rolled_back.state, SessionState::Running);
        assert!(rolled_back.result_text.is_none());
        assert!(rolled_back.completed_at.is_none());

        let committed = registry
            .mark_done_with_outcome(
                &created.id,
                Some("model-a".to_string()),
                "first payload".to_string(),
                Some("/tmp/run-a".to_string()),
            )
            .unwrap();
        assert!(committed.transitioned);
        assert_eq!(
            committed.record.result_text.as_deref(),
            Some("first payload")
        );

        let repeated = registry
            .mark_done_with_outcome(
                &created.id,
                Some("model-b".to_string()),
                "replacement payload".to_string(),
                Some("/tmp/run-b".to_string()),
            )
            .unwrap();
        assert!(!repeated.transitioned);
        assert_eq!(
            repeated.record.result_text.as_deref(),
            Some("first payload")
        );
        assert_eq!(repeated.record.model_id.as_deref(), Some("model-a"));
        assert_eq!(repeated.record.out_dir.as_deref(), Some("/tmp/run-a"));
    }

    #[test]
    fn concurrent_same_terminal_writers_preserve_exactly_one_payload() {
        use std::sync::{Arc, Barrier};

        let registry = Arc::new(Registry::in_memory().unwrap());
        let created = registry
            .create_session(NewSession {
                provider: ProviderKind::Nvidia,
                model_alias: None,
                prompt: "x".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        registry.mark_running(&created.id).unwrap();
        let barrier = Arc::new(Barrier::new(3));
        let mut joins = Vec::new();
        for label in ["first", "second"] {
            let registry = registry.clone();
            let barrier = barrier.clone();
            let task_id = created.id.clone();
            joins.push(std::thread::spawn(move || {
                barrier.wait();
                registry
                    .mark_done_with_outcome(
                        &task_id,
                        Some(format!("model-{label}")),
                        format!("payload-{label}"),
                        Some(format!("/tmp/{label}")),
                    )
                    .unwrap()
            }));
        }
        barrier.wait();
        let outcomes = joins
            .into_iter()
            .map(|join| join.join().unwrap())
            .collect::<Vec<_>>();

        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| outcome.transitioned)
                .count(),
            1
        );
        assert_eq!(
            outcomes[0].record.result_text,
            outcomes[1].record.result_text
        );
        assert_eq!(outcomes[0].record.model_id, outcomes[1].record.model_id);
        assert_eq!(outcomes[0].record.out_dir, outcomes[1].record.out_dir);
        let committed = registry.get(&created.id).unwrap();
        assert_eq!(committed.result_text, outcomes[0].record.result_text);
        assert_eq!(committed.model_id, outcomes[0].record.model_id);
        assert_eq!(committed.out_dir, outcomes[0].record.out_dir);
    }

    #[test]
    fn registry_creates_and_updates_session_lifecycle() {
        let registry = Registry::in_memory().unwrap();
        let created = registry
            .create_session(NewSession {
                provider: ProviderKind::Nvidia,
                model_alias: Some("kimi".to_string()),
                prompt: "Say hi".to_string(),
                attachments: vec!["brief.md".to_string()],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        assert_eq!(created.state, SessionState::Queued);
        assert_eq!(created.attachments, vec!["brief.md"]);
        assert!(created.one_shot);
        assert!(!created.expects_followup);
        assert_eq!(created.tab_state, TabState::None);
        assert_eq!(created.tab_deadline, None);

        let running = registry.mark_running(&created.id).unwrap();
        assert_eq!(running.state, SessionState::Running);
        assert!(running.started_at.is_some());

        let open = registry
            .mark_tab_open(&created.id, Some("2026-06-19T05:13:00Z".to_string()))
            .unwrap();
        assert_eq!(open.tab_state, TabState::Open);
        assert_eq!(open.tab_deadline.as_deref(), Some("2026-06-19T05:13:00Z"));

        let done = registry
            .mark_done(
                &created.id,
                Some("moonshotai/kimi-k2.6".to_string()),
                "hi".to_string(),
                None,
            )
            .unwrap();
        assert_eq!(done.state, SessionState::Done);
        assert_eq!(done.result_text.as_deref(), Some("hi"));
        assert_eq!(done.model_id.as_deref(), Some("moonshotai/kimi-k2.6"));

        let confirmed = registry.mark_confirmed(&created.id).unwrap();
        assert_eq!(confirmed.state, SessionState::Confirmed);
        let reclaimed = registry
            .set_tab_state(&created.id, TabState::Reclaimed)
            .unwrap();
        assert_eq!(reclaimed.tab_state, TabState::Reclaimed);
        let reaped = registry.mark_reaped(&created.id).unwrap();
        assert_eq!(reaped.state, SessionState::Reaped);
    }

    #[test]
    fn terminal_deadline_refresh_never_reopens_a_reaper_claim() {
        let registry = Registry::in_memory().unwrap();
        let created = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: None,
                prompt: "race".to_string(),
                attachments: vec![],
                one_shot: false,
                expects_followup: true,
                parent_task_id: None,
            })
            .unwrap();
        registry.mark_running(&created.id).unwrap();
        registry
            .mark_tab_open(&created.id, Some("1970-01-01T00:00:00Z".to_string()))
            .unwrap();
        registry
            .mark_done(&created.id, None, "done".to_string(), None)
            .unwrap();
        match registry.begin_tab_reclaim(&created.id, |_| None).unwrap() {
            TabReclaimClaim::Claimed(record) => {
                assert_eq!(record.tab_state, TabState::Reclaiming)
            }
            other => panic!("expected a reclaim claim, got {other:?}"),
        }

        let refreshed = registry
            .refresh_terminal_tab_deadline_if_open(&created.id, "2099-01-01T00:00:00Z".to_string())
            .unwrap();

        assert_eq!(refreshed.tab_state, TabState::Reclaiming);
        assert_ne!(
            refreshed.tab_deadline.as_deref(),
            Some("2099-01-01T00:00:00Z")
        );
        assert!(matches!(
            registry
                .extend_reusable_root_tab_deadline(&created.id, "2099-01-01T00:00:00Z".to_string()),
            Err(RegistryError::TabHoldRejected(_))
        ));
    }

    #[test]
    fn reusable_deadline_extension_rejects_unsettled_roots_and_children() {
        let registry = Registry::in_memory().unwrap();
        let parent = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: None,
                prompt: "parent".to_string(),
                attachments: vec![],
                one_shot: false,
                expects_followup: true,
                parent_task_id: None,
            })
            .unwrap();
        registry.mark_running(&parent.id).unwrap();
        registry
            .mark_tab_open(&parent.id, Some("2099-01-01T00:00:00Z".to_string()))
            .unwrap();
        assert!(matches!(
            registry
                .extend_reusable_root_tab_deadline(&parent.id, "2099-01-02T00:00:00Z".to_string()),
            Err(RegistryError::TabHoldRejected(_))
        ));
        registry
            .mark_done(&parent.id, None, "done".to_string(), None)
            .unwrap();
        assert_eq!(
            registry
                .extend_reusable_root_tab_deadline(&parent.id, "2099-01-02T00:00:00Z".to_string())
                .unwrap()
                .tab_deadline
                .as_deref(),
            Some("2099-01-02T00:00:00Z")
        );

        let child = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: None,
                prompt: "child".to_string(),
                attachments: vec![],
                one_shot: false,
                expects_followup: true,
                parent_task_id: Some(parent.id),
            })
            .unwrap();
        registry.mark_running(&child.id).unwrap();
        registry
            .mark_done(&child.id, None, "done".to_string(), None)
            .unwrap();
        registry.set_tab_state(&child.id, TabState::Open).unwrap();
        assert!(matches!(
            registry
                .extend_reusable_root_tab_deadline(&child.id, "2099-01-03T00:00:00Z".to_string()),
            Err(RegistryError::TabHoldRejected(_))
        ));
    }

    #[test]
    fn deferred_retry_round_trips_dispatch_metadata_without_holding_running_state() {
        let registry = Registry::in_memory().unwrap();
        let created = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: Some("chatgpt-pro".to_string()),
                prompt: "question".to_string(),
                attachments: vec![],
                one_shot: false,
                expects_followup: true,
                parent_task_id: None,
            })
            .unwrap();
        let configured = registry
            .configure_dispatch(&created.id, Some("ask"), "workflow-a", true)
            .unwrap();
        assert_eq!(configured.queue_group_id.as_deref(), Some("workflow-a"));
        registry.mark_running(&created.id).unwrap();
        let deferred = registry
            .mark_deferred(&created.id, "2026-07-10T12:00:00Z", "atlas_mini", 2)
            .unwrap();
        assert_eq!(deferred.state, SessionState::Deferred);
        assert_eq!(deferred.model_attempt, 2);
        assert_eq!(deferred.retry_mode.as_deref(), Some("atlas_mini"));
        let queued = registry.requeue_deferred(&created.id).unwrap();
        assert_eq!(queued.state, SessionState::Queued);
        assert_eq!(queued.not_before, None);
        assert_eq!(queued.model_attempt, 2);
    }

    #[test]
    fn cancel_and_dispatch_race_never_resurrects_the_task() {
        let registry = Arc::new(Registry::in_memory().unwrap());
        let created = registry
            .create_session(NewSession {
                provider: ProviderKind::Nvidia,
                model_alias: None,
                prompt: "cancel race".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        let barrier = Arc::new(Barrier::new(3));
        let cancel_registry = registry.clone();
        let cancel_barrier = barrier.clone();
        let cancel_id = created.id.clone();
        let cancel = thread::spawn(move || {
            cancel_barrier.wait();
            cancel_registry.request_cancel(&cancel_id)
        });
        let run_registry = registry.clone();
        let run_barrier = barrier.clone();
        let run_id = created.id.clone();
        let dispatch = thread::spawn(move || {
            run_barrier.wait();
            run_registry.mark_running(&run_id)
        });
        barrier.wait();
        cancel.join().unwrap().unwrap();
        let _ = dispatch.join().unwrap();

        assert_eq!(
            registry.get(&created.id).unwrap().state,
            SessionState::Cancelling,
            "an interleaved mark_running must never overwrite a persisted cancellation"
        );
        assert!(matches!(
            registry.mark_running(&created.id),
            Err(RegistryError::InvalidTransition {
                from: SessionState::Cancelling,
                ..
            })
        ));
        assert_eq!(
            registry.mark_cancelled(&created.id).unwrap().state,
            SessionState::Cancelled
        );
    }

    #[test]
    fn deferred_retry_resets_attempt_start_but_preserves_first_start() {
        let registry = Registry::in_memory().unwrap();
        let created = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: None,
                prompt: "retry timing".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        registry.mark_running(&created.id).unwrap();
        {
            let conn = registry.conn().unwrap();
            conn.execute(
                "UPDATE sessions SET started_at = '2020-01-01T00:00:00Z', attempt_started_at = '2021-01-01T00:00:00Z' WHERE id = ?1",
                params![created.id],
            )
            .unwrap();
        }
        registry
            .mark_deferred(&created.id, "2030-01-01T00:00:00Z", "atlas_mini", 2)
            .unwrap();
        registry.requeue_deferred(&created.id).unwrap();
        let second = registry.mark_running(&created.id).unwrap();
        assert_eq!(second.started_at.as_deref(), Some("2020-01-01T00:00:00Z"));
        assert_ne!(
            second.attempt_started_at.as_deref(),
            Some("2021-01-01T00:00:00Z")
        );
    }

    #[test]
    fn registry_list_filters_by_provider_and_state() {
        let registry = Registry::in_memory().unwrap();
        let nvidia = registry
            .create_session(NewSession {
                provider: ProviderKind::Nvidia,
                model_alias: None,
                prompt: "a".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: None,
                prompt: "b".to_string(),
                attachments: vec![],
                one_shot: false,
                expects_followup: true,
                parent_task_id: None,
            })
            .unwrap();
        registry
            .mark_error(&nvidia.id, "mock", "boom".to_string())
            .unwrap();

        let errors = registry.list(10, None, Some(SessionState::Error)).unwrap();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].provider, ProviderKind::Nvidia);
        let chatgpt = registry
            .list(10, Some(ProviderKind::Chatgpt), None)
            .unwrap();
        assert_eq!(chatgpt.len(), 1);
        assert_eq!(chatgpt[0].provider, ProviderKind::Chatgpt);
        assert!(!chatgpt[0].one_shot);
        assert!(chatgpt[0].expects_followup);
    }

    #[test]
    fn recovery_keyset_pages_all_rows_in_fifo_order_beyond_old_limit() {
        let registry = Registry::in_memory().unwrap();
        {
            let conn = registry.conn().unwrap();
            let tx = conn.unchecked_transaction().unwrap();
            {
                let mut insert = tx
                    .prepare(
                        "INSERT INTO sessions
                         (id, provider, state, prompt, created_at, queued_at, updated_at)
                         VALUES (?1, 'chatgpt', 'queued', '', ?2, ?2, ?2)",
                    )
                    .unwrap();
                for index in 0..10_001usize {
                    let id = format!("task-recovery-{index:05}");
                    let key = format!("2026-07-10T00:{index:05}Z");
                    insert.execute(params![id, key]).unwrap();
                }
            }
            tx.commit().unwrap();
        }

        let mut cursor: Option<RecoveryCursor> = None;
        let mut ids = Vec::new();
        loop {
            let page = registry
                .list_recovery_page(SessionState::Queued, cursor.as_ref(), 257)
                .unwrap();
            let Some(last) = page.last() else {
                break;
            };
            cursor = Some(RecoveryCursor::from_record(SessionState::Queued, last));
            ids.extend(page.into_iter().map(|record| record.id));
        }
        assert_eq!(ids.len(), 10_001);
        assert_eq!(ids.first().unwrap(), "task-recovery-00000");
        assert_eq!(ids.last().unwrap(), "task-recovery-10000");
        assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn registry_counts_sessions_by_state_for_status_endpoint() {
        let registry = Registry::in_memory().unwrap();
        let queued = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: None,
                prompt: "queued".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        let failed = registry
            .create_session(NewSession {
                provider: ProviderKind::Nvidia,
                model_alias: None,
                prompt: "failed".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        registry.mark_running(&queued.id).unwrap();
        registry
            .mark_error(&failed.id, "mock", "boom".to_string())
            .unwrap();

        let counts = registry.count_by_state().unwrap();
        assert_eq!(counts.get("running"), Some(&1));
        assert_eq!(counts.get("error"), Some(&1));
    }

    #[test]
    fn registry_migrates_old_schema_and_round_trips_tab_fields() {
        let path = unique_test_db_path("old-schema");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions (
                    id TEXT PRIMARY KEY,
                    provider TEXT NOT NULL,
                    model_alias TEXT,
                    model_id TEXT,
                    state TEXT NOT NULL,
                    prompt TEXT NOT NULL,
                    attachments_json TEXT NOT NULL DEFAULT '[]',
                    out_dir TEXT,
                    result_text TEXT,
                    error_kind TEXT,
                    error_message TEXT,
                    created_at TEXT NOT NULL,
                    queued_at TEXT NOT NULL,
                    started_at TEXT,
                    completed_at TEXT,
                    updated_at TEXT NOT NULL,
                    confirmed_at TEXT,
                    reaped_at TEXT
                );
                INSERT INTO sessions (
                    id, provider, model_alias, model_id, state, prompt, attachments_json,
                    out_dir, result_text, error_kind, error_message, created_at, queued_at,
                    started_at, completed_at, updated_at, confirmed_at, reaped_at
                ) VALUES (
                    'task-old', 'chatgpt', NULL, NULL, 'done', 'old prompt', '[]',
                    NULL, 'old answer', NULL, NULL, '2026-06-19T04:00:00Z',
                    '2026-06-19T04:00:00Z', '2026-06-19T04:01:00Z',
                    '2026-06-19T04:02:00Z', '2026-06-19T04:02:00Z', NULL, NULL
                );
                INSERT INTO sessions (
                    id, provider, model_alias, model_id, state, prompt, attachments_json,
                    out_dir, result_text, error_kind, error_message, created_at, queued_at,
                    started_at, completed_at, updated_at, confirmed_at, reaped_at
                ) VALUES (
                    'task-old-xhigh', 'chatgpt', 'chatgpt-thinking-max', NULL, 'done',
                    'final Extra High replacement', '[]', NULL, 'old xhigh answer', NULL,
                    NULL, '2026-06-19T05:00:00Z', '2026-06-19T05:00:00Z',
                    '2026-06-19T05:01:00Z', '2026-06-19T05:02:00Z',
                    '2026-06-19T05:02:00Z', NULL, NULL
                );",
            )
            .unwrap();
        }

        let registry = Registry::open(&path).unwrap();
        let old = registry.get("task-old").unwrap();
        assert!(old.one_shot);
        assert!(!old.expects_followup);
        assert_eq!(old.tab_state, TabState::None);
        assert_eq!(old.tab_deadline, None);
        assert_eq!(
            registry.expected_result_contract("task-old").unwrap(),
            crate::session::ExpectedResultContract {
                result_role: ResultRole::Final,
                activity_requirement: ActivityRequirement::ProThinking,
            }
        );
        assert_eq!(
            registry.expected_result_contract("task-old-xhigh").unwrap(),
            crate::session::ExpectedResultContract {
                result_role: ResultRole::Final,
                activity_requirement: ActivityRequirement::ThinkingEvidence,
            },
            "legacy rows must be backfilled from their prompt-aware immutable contract"
        );
        // Stage M: the migrated old row gains a NULL parent_task_id (it is a root session).
        assert_eq!(old.parent_task_id, None);

        let created = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: Some("gpt".to_string()),
                prompt: "new".to_string(),
                attachments: vec![],
                one_shot: false,
                expects_followup: true,
                parent_task_id: None,
            })
            .unwrap();
        assert!(!created.one_shot);
        assert!(created.expects_followup);
        let extended = registry
            .extend_tab_deadline(&created.id, "2026-06-19T07:43:00Z".to_string())
            .unwrap();
        assert_eq!(extended.tab_state, TabState::Open);
        assert_eq!(
            extended.tab_deadline.as_deref(),
            Some("2026-06-19T07:43:00Z")
        );

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn registry_migrates_activity_requirement_check_and_preserves_foreign_keys() {
        let path = unique_test_db_path("activity-requirement-check");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
            conn.execute_batch(&super::sessions_table_sql("sessions", false, false))
                .unwrap();
            conn.execute_batch(
                "CREATE TABLE artifacts (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     task_id TEXT NOT NULL,
                     kind TEXT NOT NULL,
                     source_path TEXT NOT NULL,
                     archived_path TEXT NOT NULL,
                     content_bytes INTEGER NOT NULL DEFAULT 0,
                     sha256 TEXT NOT NULL DEFAULT '',
                     created_at TEXT NOT NULL,
                     UNIQUE(task_id, archived_path),
                     FOREIGN KEY(task_id) REFERENCES sessions(id) ON DELETE CASCADE
                 );
                 INSERT INTO sessions (
                     id, provider, state, prompt, created_at, queued_at, updated_at
                 ) VALUES (
                     'task-old-check', 'chatgpt', 'done', 'legacy',
                     '2026-08-01T00:00:00Z', '2026-08-01T00:00:00Z',
                     '2026-08-01T00:00:01Z'
                 );
                 INSERT INTO artifacts (
                     task_id, kind, source_path, archived_path, created_at
                 ) VALUES (
                     'task-old-check', 'result', 'source', 'archive',
                     '2026-08-01T00:00:01Z'
                 );",
            )
            .unwrap();
        }

        let registry = Registry::open(&path).unwrap();
        assert_eq!(registry.get("task-old-check").unwrap().prompt, "legacy");
        let created = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: Some("chatgpt-thinking-max".to_string()),
                prompt: "final Extra High replacement".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        assert_eq!(
            registry.expected_result_contract(&created.id).unwrap(),
            crate::session::ExpectedResultContract {
                result_role: ResultRole::Final,
                activity_requirement: ActivityRequirement::ThinkingEvidence,
            }
        );
        {
            let conn = registry.conn().unwrap();
            let schema: String = conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'sessions'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(schema.contains("'thinking-evidence'"));
            let artifact_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM artifacts WHERE task_id = 'task-old-check'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(artifact_count, 1);
            let mut foreign_key_check = conn.prepare("PRAGMA foreign_key_check").unwrap();
            assert!(foreign_key_check
                .query([])
                .unwrap()
                .next()
                .unwrap()
                .is_none());
        }

        drop(registry);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn required_app_metadata_is_persisted_updated_and_deleted() {
        let registry = Registry::in_memory().unwrap();
        let session = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: Some("chatgpt-thinking-max".to_string()),
                prompt: "@Example App\nInspect the fixture.".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        assert_eq!(registry.required_app(&session.id).unwrap(), None);
        registry
            .set_required_app(&session.id, Some("Example App"))
            .unwrap();
        assert_eq!(
            registry.required_app(&session.id).unwrap().as_deref(),
            Some("Example App")
        );
        registry
            .set_required_app(&session.id, Some("Example App"))
            .unwrap();
        assert_eq!(
            registry.required_app(&session.id).unwrap().as_deref(),
            Some("Example App")
        );
        registry.set_required_app(&session.id, None).unwrap();
        assert_eq!(registry.required_app(&session.id).unwrap(), None);
        assert!(matches!(
            registry.set_required_app("missing-task", Some("Example App")),
            Err(RegistryError::NotFound(_))
        ));
    }

    #[test]
    fn result_contract_is_persisted_once_and_not_rederived_from_model_alias() {
        let registry = Registry::in_memory().unwrap();
        let session = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: Some("chatgpt-thinking-max".to_string()),
                prompt: "@GitHub\nconnector prefetch".to_string(),
                attachments: vec![],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .unwrap();
        let expected = crate::session::ExpectedResultContract {
            result_role: ResultRole::ConnectorIntermediate,
            activity_requirement: ActivityRequirement::NotRequired,
        };
        assert_eq!(
            registry.expected_result_contract(&session.id).unwrap(),
            expected
        );

        registry
            .conn()
            .unwrap()
            .execute(
                "UPDATE sessions SET model_alias = 'chatgpt-pro' WHERE id = ?1",
                params![session.id],
            )
            .unwrap();
        assert_eq!(
            registry.expected_result_contract(&session.id).unwrap(),
            expected,
            "the immutable result contract must not follow later model-alias changes"
        );
    }

    fn unique_test_db_path(name: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "webai-dispatch-registry-test-{name}-{nanos}.sqlite3"
        ))
    }
}
