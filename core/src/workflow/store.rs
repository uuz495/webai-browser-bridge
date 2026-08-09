//! S4 durable receipt-chain store (option-0, single honest daemon process).
//!
//! Provides the durable primitives the workflow state machine (a later chunk) wraps
//! in one critical section under [`WorkflowStore::lock_txn`]:
//!
//! * **create-once receipts** — written via temp-file + `hard_link` so the content is
//!   fully `fsync`ed before the final name is atomically claimed; a second write of
//!   the same identity is rejected unless byte-identical (idempotent retry).
//! * **durable consumed-jti set** — one `O_CREAT|O_EXCL` marker file per `jti`, so a
//!   replay is rejected even across a daemon restart (delta 7; the in-memory
//!   `gate::lease::ConsumedLeases` alone loses this on restart).
//! * **append-only log** — each entry carries a contiguous `seq` and a `prev_hash`
//!   link to the previous entry's content hash (delta 11), `fsync`ed before it counts
//!   as committed; a torn trailing line from a crash mid-append is truncated at
//!   `open` so recovery sees either the old-complete or new-complete state (delta 7).
//!
//! ## D8 honesty (HARD constraint)
//! This is a *cooperative* store. A same-uid actor can read/write the directory
//! directly and forge or delete receipts/jtis/log entries; the `seq`/`prev_hash`
//! chain only detects INTERIOR omission/reordering/corruption by an honest reader —
//! NOT suffix truncation (no anchored tip), and nothing at all against same-uid
//! tampering. Nothing here is tamper-proof against a malicious same-uid agent (see
//! `receipt.rs` and the design).

use super::receipt::{
    canonical_bytes, content_hash, is_safe_path_component, LogEntry, Receipt, GENESIS_PREV_HASH,
    SCHEMA_VERSION,
};
use std::collections::HashSet;
#[cfg(unix)]
use std::fs::File;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Maximum canonical size of a single log entry's `detail` (delta 13: bounded sizes).
pub const MAX_LOG_DETAIL_BYTES: usize = 16 * 1024;

const RECEIPTS_DIR: &str = "receipts";
const JTI_DIR: &str = "jti";
const TASK_DIR: &str = "task";
const LOG_FILE: &str = "log.jsonl";
const STATE_FILE: &str = "state.json";
const ARCHIVE_DIR: &str = "archive";

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("workflow store io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("workflow store serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("unsafe path component in receipt/jti identity: {0:?}")]
    UnsafeComponent(String),
    #[error("receipt schema version {0} is not the supported version {SCHEMA_VERSION}")]
    UnsupportedSchema(u32),
    #[error("duplicate receipt {0:?} with conflicting content (create-once violated)")]
    ConflictingReceipt(String),
    #[error("log detail exceeds {MAX_LOG_DETAIL_BYTES} bytes")]
    OversizedLogDetail,
    #[error("log chain broken at seq {seq}: {reason}")]
    LogChainBroken { seq: u64, reason: String },
    #[error("corrupt receipt file {0:?}")]
    CorruptReceipt(String),
}

/// Outcome of a create-once receipt write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PutOutcome {
    /// The receipt did not exist and was created.
    Created,
    /// A byte-identical receipt already existed (idempotent retry — accepted).
    AlreadyIdentical,
}

/// Summary of the recovery scan performed at [`WorkflowStore::open`].
#[derive(Debug, Clone)]
pub struct RecoveryScan {
    pub receipts: Vec<Receipt>,
    pub consumed_jtis: HashSet<String>,
    pub log_entries: usize,
    /// A torn trailing log line (crash mid-append) was truncated during recovery.
    pub truncated_torn_log: bool,
}

/// Tip of the append-only log: next sequence number + the previous entry's hash.
#[derive(Debug, Clone)]
struct LogTip {
    next_seq: u64,
    prev_hash: String,
}

pub struct WorkflowStore {
    root: PathBuf,
    /// Coarse workflow lock: the state machine holds this across a whole
    /// verify+reserve-jti+write-receipt+append-log+update-state transaction so the
    /// daemon exposes either the old-complete or new-complete state (delta 7).
    txn: Mutex<()>,
    /// Protects the cached log tip across concurrent appends within the process.
    log_tip: Mutex<LogTip>,
    truncated_torn_log: bool,
}

impl WorkflowStore {
    /// Open (creating if needed) the store rooted at `root`. `root` MUST live outside
    /// the target worktree, or be `.gitignore`d AND excluded from the stage
    /// cleanliness check, so receipt creation cannot dirty the tree and deadlock the
    /// next stage (delta 6 — enforced by the caller that chooses `root`). Runs log
    /// crash-recovery: a torn trailing line is truncated; any earlier corruption or a
    /// broken hash chain fails closed.
    pub fn open(root: PathBuf) -> Result<Self, StoreError> {
        fs::create_dir_all(root.join(RECEIPTS_DIR))?;
        fs::create_dir_all(root.join(JTI_DIR))?;
        fs::create_dir_all(root.join(TASK_DIR))?;
        fs::create_dir_all(root.join(ARCHIVE_DIR))?;

        let (entries, truncated) = recover_log(&root.join(LOG_FILE))?;
        let tip = match entries.last() {
            None => LogTip {
                next_seq: 0,
                prev_hash: GENESIS_PREV_HASH.to_string(),
            },
            Some(last) => LogTip {
                next_seq: last.seq + 1,
                prev_hash: content_hash(last)?,
            },
        };

        Ok(Self {
            root,
            txn: Mutex::new(()),
            log_tip: Mutex::new(tip),
            truncated_torn_log: truncated,
        })
    }

    /// Acquire the coarse workflow transaction lock. The state machine holds the
    /// returned guard for the duration of a multi-step transition.
    pub fn lock_txn(&self) -> MutexGuard<'_, ()> {
        self.txn.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Full recovery scan: receipts, consumed jtis, log length. Used at daemon
    /// startup to reconstruct authorization state without trusting volatile memory.
    pub fn recover(&self) -> Result<RecoveryScan, StoreError> {
        let receipts = self.list_receipts()?;
        let consumed_jtis = self.list_consumed_jtis()?;
        let log_entries = self.read_log()?.len();
        Ok(RecoveryScan {
            receipts,
            consumed_jtis,
            log_entries,
            truncated_torn_log: self.truncated_torn_log,
        })
    }

    // --- receipts -------------------------------------------------------------

    /// Create-once durable receipt write. Returns [`PutOutcome::Created`] on first
    /// write, [`PutOutcome::AlreadyIdentical`] for a byte-identical retry, and
    /// [`StoreError::ConflictingReceipt`] if a *different* receipt already claimed the
    /// same identity (a create-once violation — fail closed).
    pub fn put_receipt(&self, receipt: &Receipt) -> Result<PutOutcome, StoreError> {
        if receipt.schema_version != SCHEMA_VERSION {
            return Err(StoreError::UnsupportedSchema(receipt.schema_version));
        }
        // Validate every filename-bearing component before touching the path.
        self.guard_component(&receipt.tuple.workflow_id)?;
        self.guard_component(&receipt.tuple.baseline_commit)?;
        let stem = receipt.file_stem();
        self.guard_component(&stem)?;

        let name = format!("{stem}.json");
        let bytes = canonical_bytes(receipt)?;
        let dir = self.root.join(RECEIPTS_DIR);
        match create_once(&dir, &name, &bytes)? {
            CreateOnce::Created => Ok(PutOutcome::Created),
            CreateOnce::AlreadyExists => {
                // F1.1 idempotency: a crash between writing the receipt and advancing
                // the state is resumed by re-running the transition, which rebuilds the
                // receipt with a fresh `created_at`. Treat a receipt that is identical
                // EXCEPT for `created_at` as the same transition (idempotent), so the
                // resume completes instead of failing as a create-once conflict. A
                // genuinely different receipt at the same identity is still a conflict.
                let existing_bytes = fs::read(dir.join(&name))?;
                let existing: Receipt = serde_json::from_slice(&existing_bytes)
                    .map_err(|_| StoreError::CorruptReceipt(stem.clone()))?;
                let mut normalized = existing;
                normalized.created_at = receipt.created_at;
                if &normalized == receipt {
                    Ok(PutOutcome::AlreadyIdentical)
                } else {
                    Err(StoreError::ConflictingReceipt(stem))
                }
            }
        }
    }

    /// Read one receipt by its [`Receipt::file_stem`], or `None` if absent.
    pub fn get_receipt(&self, stem: &str) -> Result<Option<Receipt>, StoreError> {
        self.guard_component(stem)?;
        let path = self.root.join(RECEIPTS_DIR).join(format!("{stem}.json"));
        match fs::read(&path) {
            Ok(bytes) => {
                let r: Receipt = serde_json::from_slice(&bytes)
                    .map_err(|_| StoreError::CorruptReceipt(stem.to_string()))?;
                if r.schema_version != SCHEMA_VERSION {
                    return Err(StoreError::UnsupportedSchema(r.schema_version));
                }
                Ok(Some(r))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// All receipts currently on disk (recovery / verification).
    pub fn list_receipts(&self) -> Result<Vec<Receipt>, StoreError> {
        let dir = self.root.join(RECEIPTS_DIR);
        let mut out = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || !name.ends_with(".json") {
                continue; // skip temp/hidden + non-receipt files
            }
            let bytes = fs::read(entry.path())?;
            let r: Receipt = serde_json::from_slice(&bytes)
                .map_err(|_| StoreError::CorruptReceipt(name.to_string()))?;
            if r.schema_version != SCHEMA_VERSION {
                return Err(StoreError::UnsupportedSchema(r.schema_version));
            }
            out.push(r);
        }
        Ok(out)
    }

    // --- durable consumed-jti set --------------------------------------------

    /// Atomically claim a `jti`. `Ok(true)` = first use (the lease may proceed);
    /// `Ok(false)` = replay (reject). Durable: the marker survives a daemon restart,
    /// closing the cross-restart replay window (delta 7).
    pub fn consume_jti(&self, jti: &str) -> Result<bool, StoreError> {
        self.guard_component(jti)?;
        let dir = self.root.join(JTI_DIR);
        let path = dir.join(jti);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => {
                file.sync_all()?;
                fsync_dir(&dir)?;
                Ok(true)
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Whether a `jti` has already been consumed (durable).
    pub fn is_jti_consumed(&self, jti: &str) -> Result<bool, StoreError> {
        self.guard_component(jti)?;
        Ok(self.root.join(JTI_DIR).join(jti).exists())
    }

    /// Atomically reserve a `task_id` (F3.5). `Ok(true)` = newly reserved; `Ok(false)`
    /// = already in use (reject the duplicate). Durable across restart, so a task id is
    /// never silently reused by two stages/attempts.
    pub fn reserve_task_id(&self, task_id: &str) -> Result<bool, StoreError> {
        self.guard_component(task_id)?;
        let dir = self.root.join(TASK_DIR);
        let path = dir.join(task_id);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => {
                file.sync_all()?;
                fsync_dir(&dir)?;
                Ok(true)
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    fn list_consumed_jtis(&self) -> Result<HashSet<String>, StoreError> {
        let dir = self.root.join(JTI_DIR);
        let mut out = HashSet::new();
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            out.insert(name);
        }
        Ok(out)
    }

    // --- append-only log ------------------------------------------------------

    /// Idempotently append a log entry for a transition (R2-1). If an entry tagged with
    /// `transition_id` already exists, return it WITHOUT appending; otherwise append one
    /// tagged with that id. This guarantees a transition's log entry exists exactly once
    /// no matter where a crash landed (between receipt-write and log-append, or after),
    /// closing the "advance with no log entry" window that gating on `Created` left open.
    pub fn append_log_once(
        &self,
        transition_id: &str,
        event: &str,
        ts: u64,
        mut detail: serde_json::Value,
    ) -> Result<LogEntry, StoreError> {
        if let Some(existing) = self
            .read_log()?
            .into_iter()
            .find(|e| e.detail.get("transition_id").and_then(|v| v.as_str()) == Some(transition_id))
        {
            return Ok(existing);
        }
        if let Some(obj) = detail.as_object_mut() {
            obj.insert("transition_id".to_string(), transition_id.into());
        }
        self.append_log(event, ts, detail)
    }

    /// Append one log entry, linking it to the previous entry's content hash with a
    /// contiguous `seq`. `fsync`ed before returning, so a returned entry is durable.
    pub fn append_log(
        &self,
        event: &str,
        ts: u64,
        detail: serde_json::Value,
    ) -> Result<LogEntry, StoreError> {
        let detail_bytes = canonical_bytes(&detail)?;
        if detail_bytes.len() > MAX_LOG_DETAIL_BYTES {
            return Err(StoreError::OversizedLogDetail);
        }

        let mut tip = self.log_tip.lock().unwrap_or_else(|p| p.into_inner());
        let entry = LogEntry {
            seq: tip.next_seq,
            prev_hash: tip.prev_hash.clone(),
            ts,
            event: event.to_string(),
            detail,
        };
        let mut line = canonical_bytes(&entry)?;
        line.push(b'\n');

        let log_path = self.root.join(LOG_FILE);
        // F1.2: if this append creates log.jsonl, the new directory entry itself must be
        // fsynced for the first record to survive a crash.
        let first_create = !log_path.exists();
        let mut file = OpenOptions::new()
            .append(true)
            .create(true)
            .open(&log_path)?;
        file.write_all(&line)?;
        file.sync_all()?;
        if first_create {
            fsync_dir(&self.root)?;
        }

        tip.next_seq = entry.seq + 1;
        tip.prev_hash = content_hash(&entry)?;
        Ok(entry)
    }

    /// Read and verify the whole log chain (seq contiguous from 0, each `prev_hash`
    /// linking the prior entry's content hash). Fails closed on any break (delta 11).
    pub fn read_log(&self) -> Result<Vec<LogEntry>, StoreError> {
        let (entries, _truncated) = recover_log(&self.root.join(LOG_FILE))?;
        Ok(entries)
    }

    // --- mutable per-workflow state files (atomic overwrite) ------------------

    /// Atomically overwrite a workflow's state file (temp-file + rename + dir fsync).
    /// State is keyed per `workflow_id` (`state-<workflow_id>.json`) so multiple plans
    /// can be active at once; only this file is per-workflow — `jti/`, `task/`,
    /// `receipts/`, and `log.jsonl` remain GLOBAL. Unlike a receipt this is mutable; a
    /// crash leaves either the old or new content, never a half-written file (delta 7).
    pub fn write_state<T: serde::Serialize>(
        &self,
        workflow_id: &str,
        value: &T,
    ) -> Result<(), StoreError> {
        self.guard_component(workflow_id)?;
        let bytes = canonical_bytes(value)?;
        self.atomic_write(&state_file_name(workflow_id), &bytes)
    }

    /// Read a workflow's state file, or `None` if it has never been written.
    pub fn read_state<T: serde::de::DeserializeOwned>(
        &self,
        workflow_id: &str,
    ) -> Result<Option<T>, StoreError> {
        self.guard_component(workflow_id)?;
        match fs::read(self.root.join(state_file_name(workflow_id))) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Read a workflow's state file as RAW bytes, or `None` if it has never been written. The
    /// caller (machine load path, Phase 0c item 6) preflights `schema_version` from these bytes
    /// BEFORE typed deserialization, so a future wire-incompatible state fails closed with a clear
    /// version error rather than a generic serde error. Reading once keeps the preflight and the
    /// typed parse consistent.
    pub fn read_state_bytes(&self, workflow_id: &str) -> Result<Option<Vec<u8>>, StoreError> {
        self.guard_component(workflow_id)?;
        match fs::read(self.root.join(state_file_name(workflow_id))) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// All workflow ids that currently have a `state-<id>.json` on disk. Skips the legacy
    /// single-active `state.json` (no `-` separator) and dotfiles/temp files.
    pub fn list_workflow_ids(&self) -> Result<Vec<String>, StoreError> {
        let mut out = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') {
                continue; // temp/hidden files
            }
            // `state.json` (legacy) has no `state-` prefix, so it is skipped here.
            if let Some(rest) = name.strip_prefix("state-") {
                if let Some(id) = rest.strip_suffix(".json") {
                    if !id.is_empty() {
                        out.push(id.to_string());
                    }
                }
            }
        }
        out.sort(); // deterministic operator listing
        Ok(out)
    }

    /// Move an active state file into the permanent workflow archive. Receipt/task/JTI history and
    /// the append-only log remain untouched. Archive names are timestamped, so reusing a workflow id
    /// never overwrites earlier lifecycle records.
    pub fn archive_state(&self, workflow_id: &str) -> Result<Option<PathBuf>, StoreError> {
        self.guard_component(workflow_id)?;
        let _txn = self.lock_txn();
        let source = self.root.join(state_file_name(workflow_id));
        if !source.exists() {
            return Ok(None);
        }
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_millis();
        let archive_dir = self.root.join(ARCHIVE_DIR);
        let destination = archive_dir.join(format!("{stamp}-{}", state_file_name(workflow_id)));
        fs::rename(&source, &destination)?;
        fsync_dir(&archive_dir)?;
        fsync_dir(&self.root)?;
        Ok(Some(destination))
    }

    pub fn state_idle_for(
        &self,
        workflow_id: &str,
        now: SystemTime,
    ) -> Result<Option<Duration>, StoreError> {
        self.guard_component(workflow_id)?;
        let path = self.root.join(state_file_name(workflow_id));
        match fs::metadata(path) {
            Ok(metadata) => Ok(metadata
                .modified()
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    /// One-shot migration of the legacy single-active `state.json` to the per-id layout.
    /// If `state.json` exists, its `workflow_id` is read and the file content is written to
    /// `state-<id>.json` (only when that target does not already exist), then `state.json`
    /// is removed. Idempotent: a no-op when `state.json` is absent. Called by
    /// `WorkflowRegistry::open` so a previously-active workflow still resolves by its id.
    pub fn migrate_legacy_state(&self) -> Result<(), StoreError> {
        let legacy = self.root.join(STATE_FILE);
        let bytes = match fs::read(&legacy) {
            Ok(b) => b,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        #[derive(serde::Deserialize)]
        struct LegacyId {
            workflow_id: String,
        }
        let LegacyId { workflow_id } = serde_json::from_slice(&bytes)?;
        self.guard_component(&workflow_id)?;
        let target = self.root.join(state_file_name(&workflow_id));
        if !target.exists() {
            // Re-use the legacy bytes verbatim (they were already canonical when written).
            self.atomic_write(&state_file_name(&workflow_id), &bytes)?;
        }
        match fs::remove_file(&legacy) {
            Ok(()) => {}
            // A concurrent open/migrator may have removed it first; that is success, not a
            // spurious bootstrap failure (single-daemon-per-store is the contract, but be robust).
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        fsync_dir(&self.root)?;
        Ok(())
    }

    // --- helpers --------------------------------------------------------------

    /// Atomic overwrite of `root/final_name` (temp-file + fsync + rename + dir fsync).
    fn atomic_write(&self, final_name: &str, bytes: &[u8]) -> Result<(), StoreError> {
        let temp = self.root.join(unique_temp_name());
        {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)?;
            f.write_all(bytes)?;
            f.sync_all()?;
        }
        replace_file(&temp, &self.root.join(final_name))?;
        fsync_dir(&self.root)?;
        Ok(())
    }

    fn guard_component(&self, s: &str) -> Result<(), StoreError> {
        if is_safe_path_component(s) {
            Ok(())
        } else {
            Err(StoreError::UnsafeComponent(s.to_string()))
        }
    }
}

enum CreateOnce {
    Created,
    AlreadyExists,
}

/// Write `bytes` to a unique temp file (fully `fsync`ed), then atomically claim
/// `dir/name` via `hard_link`. `hard_link` fails with `AlreadyExists` if the name is
/// already taken — giving both atomic content and create-once semantics on one fs.
fn create_once(dir: &Path, name: &str, bytes: &[u8]) -> Result<CreateOnce, StoreError> {
    let final_path = dir.join(name);
    let temp = dir.join(unique_temp_name());
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    let outcome = match fs::hard_link(&temp, &final_path) {
        Ok(()) => {
            fsync_dir(dir)?;
            CreateOnce::Created
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => CreateOnce::AlreadyExists,
        Err(e) => {
            let _ = fs::remove_file(&temp);
            return Err(e.into());
        }
    };
    let _ = fs::remove_file(&temp);
    Ok(outcome)
}

/// `fsync` a directory so a freshly-created/linked entry is durable.
fn fsync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()
    }
    #[cfg(windows)]
    {
        let _ = dir;
        Ok(())
    }
}

#[cfg(unix)]
fn replace_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::rename(src, dst)
}

#[cfg(windows)]
fn replace_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };

    let src_wide: Vec<u16> = src.as_os_str().encode_wide().chain(Some(0)).collect();
    let dst_wide: Vec<u16> = dst.as_os_str().encode_wide().chain(Some(0)).collect();
    let result = unsafe {
        MoveFileExW(
            src_wide.as_ptr(),
            dst_wide.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if result == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn unique_temp_name() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!(".tmp-{}-{}", std::process::id(), n)
}

/// Per-workflow state filename. The guard on `workflow_id` is the caller's job.
fn state_file_name(workflow_id: &str) -> String {
    format!("state-{workflow_id}.json")
}

/// Read the log, verifying the seq/prev_hash chain. A torn trailing line (no final
/// newline = crash mid-append) is truncated from the file and reported; any complete
/// but corrupt/mis-linked line fails closed.
fn recover_log(path: &Path) -> Result<(Vec<LogEntry>, bool), StoreError> {
    let content = match fs::read(path) {
        Ok(c) => c,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok((Vec::new(), false)),
        Err(e) => return Err(e.into()),
    };
    if content.is_empty() {
        return Ok((Vec::new(), false));
    }

    // Everything up to and including the final '\n' is "complete"; a trailing
    // fragment with no newline is a torn write.
    let last_newline = content.iter().rposition(|&b| b == b'\n');
    let (complete, torn) = match last_newline {
        Some(idx) => (&content[..=idx], content.len() > idx + 1),
        None => (&content[..0], true), // whole file is a torn fragment
    };

    let mut entries: Vec<LogEntry> = Vec::new();
    let mut expected_seq: u64 = 0;
    let mut prev_hash = GENESIS_PREV_HASH.to_string();
    for raw in complete.split(|&b| b == b'\n') {
        if raw.is_empty() {
            continue; // trailing empty after final '\n'
        }
        let entry: LogEntry =
            serde_json::from_slice(raw).map_err(|_| StoreError::LogChainBroken {
                seq: expected_seq,
                reason: "unparseable complete log line".to_string(),
            })?;
        if entry.seq != expected_seq {
            return Err(StoreError::LogChainBroken {
                seq: expected_seq,
                reason: format!("non-contiguous seq {} (expected {expected_seq})", entry.seq),
            });
        }
        if entry.prev_hash != prev_hash {
            return Err(StoreError::LogChainBroken {
                seq: entry.seq,
                reason: "prev_hash does not link the previous entry".to_string(),
            });
        }
        prev_hash = content_hash(&entry)?;
        expected_seq = entry.seq + 1;
        entries.push(entry);
    }

    if torn {
        // Truncate the torn trailing fragment so recovery is idempotent + the next
        // append starts from a clean, fully-committed prefix.
        let good_len = complete.len() as u64;
        let file = OpenOptions::new().write(true).open(path)?;
        file.set_len(good_len)?;
        file.sync_all()?;
        if let Some(parent) = path.parent() {
            fsync_dir(parent)?;
        }
    }

    Ok((entries, torn))
}

#[cfg(test)]
mod tests {
    use super::super::receipt::{
        content_hash, AuthorizationTuple, Receipt, ReceiptKind, Verdict, SCHEMA_VERSION,
    };
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_root() -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "webai-wf-store-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn tuple() -> AuthorizationTuple {
        AuthorizationTuple {
            workflow_id: "wf1".to_string(),
            plan_revision: "plan-abc".to_string(),
            baseline_commit: "deadbeef".to_string(),
            approval_epoch: 0,
        }
    }

    fn approval() -> Receipt {
        Receipt {
            schema_version: SCHEMA_VERSION,
            kind: ReceiptKind::HumanApproval,
            tuple: tuple(),
            stage_id: None,
            attempt_id: None,
            parent_commit: None,
            result_commit: None,
            impl_task_id: None,
            review_task_id: None,
            verdict: Some(Verdict::Ship),
            created_at: 1_700_000_000,
            source: "exit-plan-mode".to_string(),
        }
    }

    #[test]
    fn put_receipt_is_create_once_and_idempotent() {
        let store = WorkflowStore::open(temp_root()).unwrap();
        assert_eq!(store.put_receipt(&approval()).unwrap(), PutOutcome::Created);
        // Byte-identical retry is accepted (idempotent).
        assert_eq!(
            store.put_receipt(&approval()).unwrap(),
            PutOutcome::AlreadyIdentical
        );
    }

    #[test]
    fn put_receipt_rejects_conflicting_content_at_same_identity() {
        let store = WorkflowStore::open(temp_root()).unwrap();
        store.put_receipt(&approval()).unwrap();
        // Same identity (workflow+epoch+baseline) but different content.
        let mut forged = approval();
        forged.source = "forged".to_string();
        assert!(matches!(
            store.put_receipt(&forged),
            Err(StoreError::ConflictingReceipt(_))
        ));
    }

    #[test]
    fn put_receipt_is_idempotent_when_only_created_at_differs() {
        // F1.1: a crash-resumed transition rebuilds the receipt with a fresh wall-clock
        // created_at; that must be treated as the SAME transition (idempotent), not a
        // create-once conflict that would wedge the workflow.
        let store = WorkflowStore::open(temp_root()).unwrap();
        assert_eq!(store.put_receipt(&approval()).unwrap(), PutOutcome::Created);
        let mut resumed = approval();
        resumed.created_at += 42; // only the timestamp changed
        assert_eq!(
            store.put_receipt(&resumed).unwrap(),
            PutOutcome::AlreadyIdentical
        );
    }

    #[test]
    fn receipts_survive_reopen() {
        let root = temp_root();
        {
            let store = WorkflowStore::open(root.clone()).unwrap();
            store.put_receipt(&approval()).unwrap();
        }
        let store = WorkflowStore::open(root).unwrap();
        let got = store.get_receipt(&approval().file_stem()).unwrap();
        assert_eq!(got, Some(approval()));
        assert_eq!(store.list_receipts().unwrap().len(), 1);
    }

    #[test]
    fn unsafe_workflow_id_in_receipt_is_rejected() {
        let store = WorkflowStore::open(temp_root()).unwrap();
        let mut r = approval();
        r.tuple.workflow_id = "../escape".to_string();
        assert!(matches!(
            store.put_receipt(&r),
            Err(StoreError::UnsafeComponent(_))
        ));
    }

    #[test]
    fn jti_consume_is_durable_across_reopen() {
        let root = temp_root();
        {
            let store = WorkflowStore::open(root.clone()).unwrap();
            assert!(store.consume_jti("jti-aaa").unwrap()); // first use
            assert!(!store.consume_jti("jti-aaa").unwrap()); // replay (same process)
        }
        // delta 7: the replay is still rejected after a daemon restart.
        let store = WorkflowStore::open(root).unwrap();
        assert!(store.is_jti_consumed("jti-aaa").unwrap());
        assert!(!store.consume_jti("jti-aaa").unwrap());
        assert!(store.consume_jti("jti-bbb").unwrap());
    }

    #[test]
    fn task_id_reservation_is_durable_and_rejects_duplicates() {
        // F3.5: a task id can be reserved once; the reservation survives a restart.
        let root = temp_root();
        {
            let store = WorkflowStore::open(root.clone()).unwrap();
            assert!(store.reserve_task_id("task-a").unwrap());
            assert!(!store.reserve_task_id("task-a").unwrap());
        }
        let store = WorkflowStore::open(root).unwrap();
        assert!(!store.reserve_task_id("task-a").unwrap()); // still reserved after restart
        assert!(store.reserve_task_id("task-b").unwrap());
    }

    #[test]
    fn unsafe_jti_is_rejected() {
        let store = WorkflowStore::open(temp_root()).unwrap();
        assert!(matches!(
            store.consume_jti("../../etc/passwd"),
            Err(StoreError::UnsafeComponent(_))
        ));
    }

    #[test]
    fn log_chain_links_and_survives_reopen() {
        let root = temp_root();
        {
            let store = WorkflowStore::open(root.clone()).unwrap();
            store
                .append_log("a", 1, serde_json::json!({"x":1}))
                .unwrap();
            store
                .append_log("b", 2, serde_json::json!({"y":2}))
                .unwrap();
        }
        let store = WorkflowStore::open(root).unwrap();
        let log = store.read_log().unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].seq, 0);
        assert_eq!(log[0].prev_hash, GENESIS_PREV_HASH);
        assert_eq!(log[1].seq, 1);
        assert_eq!(log[1].prev_hash, content_hash(&log[0]).unwrap());
        // A fresh append after reopen continues the chain.
        let next = store.append_log("c", 3, serde_json::json!({})).unwrap();
        assert_eq!(next.seq, 2);
        assert_eq!(next.prev_hash, content_hash(&log[1]).unwrap());
    }

    #[test]
    fn torn_trailing_log_line_is_truncated_on_open() {
        let root = temp_root();
        {
            let store = WorkflowStore::open(root.clone()).unwrap();
            store.append_log("a", 1, serde_json::json!({})).unwrap();
        }
        // Simulate a crash mid-append: a partial line with no trailing newline.
        let log_path = root.join(LOG_FILE);
        let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
        f.write_all(br#"{"seq":1,"prev_hash":"deadb"#).unwrap();
        f.sync_all().unwrap();

        let store = WorkflowStore::open(root).unwrap();
        let log = store.read_log().unwrap();
        assert_eq!(log.len(), 1); // torn line dropped
                                  // The next append cleanly continues from seq 1 (not a duplicate/garbage line).
        let next = store.append_log("b", 2, serde_json::json!({})).unwrap();
        assert_eq!(next.seq, 1);
        let reread = store.read_log().unwrap();
        assert_eq!(reread.len(), 2);
    }

    #[test]
    fn tampered_complete_log_line_fails_closed() {
        let root = temp_root();
        let store = WorkflowStore::open(root.clone()).unwrap();
        store.append_log("a", 1, serde_json::json!({})).unwrap();
        store.append_log("b", 2, serde_json::json!({})).unwrap();
        // Corrupt a COMPLETE middle line's content so its hash no longer links.
        let log_path = root.join(LOG_FILE);
        let mut content = fs::read_to_string(&log_path).unwrap();
        content = content.replacen("\"a\"", "\"A-TAMPERED\"", 1);
        fs::write(&log_path, content).unwrap();
        // A new reader detects the broken chain at the following entry (fail closed).
        let store = WorkflowStore::open(root);
        assert!(matches!(store, Err(StoreError::LogChainBroken { .. })));
    }

    #[test]
    fn oversized_log_detail_is_rejected() {
        let store = WorkflowStore::open(temp_root()).unwrap();
        let big = "x".repeat(MAX_LOG_DETAIL_BYTES + 1);
        assert!(matches!(
            store.append_log("e", 1, serde_json::json!({ "blob": big })),
            Err(StoreError::OversizedLogDetail)
        ));
    }

    #[test]
    fn per_id_state_round_trips_and_is_isolated() {
        let store = WorkflowStore::open(temp_root()).unwrap();
        store
            .write_state("wf-a", &serde_json::json!({"v": 1}))
            .unwrap();
        store
            .write_state("wf-b", &serde_json::json!({"v": 2}))
            .unwrap();
        let a: Option<serde_json::Value> = store.read_state("wf-a").unwrap();
        let b: Option<serde_json::Value> = store.read_state("wf-b").unwrap();
        assert_eq!(a.unwrap()["v"], 1);
        assert_eq!(b.unwrap()["v"], 2);
        // An id that was never written reads back as absent (fail-closed for the caller).
        let none: Option<serde_json::Value> = store.read_state("wf-missing").unwrap();
        assert!(none.is_none());
        // Unsafe ids are rejected before any path is touched.
        assert!(matches!(
            store.write_state("../escape", &serde_json::json!({})),
            Err(StoreError::UnsafeComponent(_))
        ));
    }

    #[test]
    fn archived_workflow_leaves_active_listing_but_is_never_deleted() {
        let root = temp_root();
        let store = WorkflowStore::open(root.clone()).unwrap();
        store
            .write_state("wf-archive", &serde_json::json!({"phase": "done"}))
            .unwrap();
        let archived = store.archive_state("wf-archive").unwrap().unwrap();
        assert!(archived.exists());
        assert!(archived.starts_with(root.join(ARCHIVE_DIR)));
        assert!(store.list_workflow_ids().unwrap().is_empty());
        let active: Option<serde_json::Value> = store.read_state("wf-archive").unwrap();
        assert!(active.is_none());
        assert!(store.archive_state("wf-archive").unwrap().is_none());
    }

    #[test]
    fn list_workflow_ids_skips_legacy_and_dotfiles() {
        let root = temp_root();
        let store = WorkflowStore::open(root.clone()).unwrap();
        store.write_state("wf-a", &serde_json::json!({})).unwrap();
        store.write_state("wf-b", &serde_json::json!({})).unwrap();
        // A legacy single-active file and a dotfile must NOT appear as workflow ids.
        fs::write(root.join(STATE_FILE), b"{}").unwrap();
        fs::write(root.join(".hidden"), b"{}").unwrap();
        let mut ids = store.list_workflow_ids().unwrap();
        ids.sort();
        assert_eq!(ids, vec!["wf-a".to_string(), "wf-b".to_string()]);
    }

    #[test]
    fn migrate_legacy_state_moves_to_per_id_and_is_idempotent() {
        let root = temp_root();
        let store = WorkflowStore::open(root.clone()).unwrap();
        // A legacy state.json carrying its own workflow_id.
        fs::write(
            root.join(STATE_FILE),
            serde_json::to_vec(&serde_json::json!({"workflow_id": "legacy-wf", "phase": "draft"}))
                .unwrap(),
        )
        .unwrap();
        store.migrate_legacy_state().unwrap();
        // The legacy file is gone; the per-id file is resolvable.
        assert!(!root.join(STATE_FILE).exists());
        let migrated: Option<serde_json::Value> = store.read_state("legacy-wf").unwrap();
        assert_eq!(migrated.unwrap()["phase"], "draft");
        assert_eq!(
            store.list_workflow_ids().unwrap(),
            vec!["legacy-wf".to_string()]
        );
        // Idempotent: a second migration with no legacy file is a no-op.
        store.migrate_legacy_state().unwrap();
        assert_eq!(
            store.list_workflow_ids().unwrap(),
            vec!["legacy-wf".to_string()]
        );
    }

    #[test]
    fn migrate_legacy_state_keeps_existing_per_id_target() {
        let root = temp_root();
        let store = WorkflowStore::open(root.clone()).unwrap();
        // A per-id file already exists for this id; the legacy file must not clobber it.
        store
            .write_state(
                "dup-wf",
                &serde_json::json!({"workflow_id": "dup-wf", "v": "current"}),
            )
            .unwrap();
        fs::write(
            root.join(STATE_FILE),
            serde_json::to_vec(&serde_json::json!({"workflow_id": "dup-wf", "v": "stale"}))
                .unwrap(),
        )
        .unwrap();
        store.migrate_legacy_state().unwrap();
        assert!(!root.join(STATE_FILE).exists());
        let kept: Option<serde_json::Value> = store.read_state("dup-wf").unwrap();
        assert_eq!(kept.unwrap()["v"], "current");
    }

    #[test]
    fn recover_reports_receipts_jtis_and_log() {
        let store = WorkflowStore::open(temp_root()).unwrap();
        store.put_receipt(&approval()).unwrap();
        store.consume_jti("jti-x").unwrap();
        store.append_log("e", 1, serde_json::json!({})).unwrap();
        let scan = store.recover().unwrap();
        assert_eq!(scan.receipts.len(), 1);
        assert!(scan.consumed_jtis.contains("jti-x"));
        assert_eq!(scan.log_entries, 1);
        assert!(!scan.truncated_torn_log);
    }
}
