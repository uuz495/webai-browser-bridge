//! Persistent, bounded, owner-readable metadata audit log for the core daemon.
//!
//! One line is written when a task is accepted and one when it reaches a terminal state. Every
//! field is metadata-only and passes through `gate::sanitize_field`; prompt/result text, attachment
//! paths/names, operator error messages, and the free-form model alias never enter this sink.
//!
//! The writer opens, appends, fsyncs, and closes for every line. Rotation is serialized with append
//! inside this process and uses an atomic rename of the complete live inode. A crash after rename
//! can leave the live pathname absent, but never destroys the renamed evidence; startup/next-write
//! recovery recreates the live file, archives an incomplete trailing record without truncating it,
//! repairs owner-only permissions, and prunes only archives beyond the configured retention cap.

use crate::provider::ProviderKind;
use crate::session::SessionState;
use gate::sanitize_field;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::warn;
use uuid::Uuid;

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

const AUDIT_FILE_NAME: &str = "webai-dispatch-audit.log";
const ARCHIVE_MARKER: &str = ".archive-";
pub(crate) const DEFAULT_AUDIT_LOG_MAX_BYTES: u64 = 20 * 1024 * 1024;
pub(crate) const DEFAULT_AUDIT_LOG_KEEP_FILES: usize = 5;
pub(crate) const MIN_AUDIT_LOG_MAX_BYTES: u64 = 4 * 1024;
pub(crate) const MAX_AUDIT_LOG_KEEP_FILES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AuditPolicy {
    max_bytes: u64,
    keep_files: usize,
}

impl AuditPolicy {
    const DEFAULT: Self = Self {
        max_bytes: DEFAULT_AUDIT_LOG_MAX_BYTES,
        keep_files: DEFAULT_AUDIT_LOG_KEEP_FILES,
    };
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AuditRecoveryReport {
    pub recreated_live: bool,
    pub archived_partial_live: bool,
    pub archived_oversized_live: bool,
    pub pruned_archives: usize,
}

impl AuditRecoveryReport {
    pub fn changed(self) -> bool {
        self.recreated_live
            || self.archived_partial_live
            || self.archived_oversized_live
            || self.pruned_archives > 0
    }
}

#[derive(Debug, Clone)]
pub(crate) struct AuditLog {
    inner: Arc<AuditLogInner>,
}

#[derive(Debug)]
struct AuditLogInner {
    path: Option<PathBuf>,
    policy: AuditPolicy,
    io_lock: Mutex<()>,
}

impl AuditLog {
    pub(crate) fn for_registry(registry_path: &Path, max_bytes: u64, keep_files: usize) -> Self {
        let path = registry_path.with_file_name(AUDIT_FILE_NAME);
        Self::new(
            Some(path),
            AuditPolicy {
                max_bytes,
                keep_files,
            },
        )
    }

    pub(crate) fn disabled() -> Self {
        Self::new(None, AuditPolicy::DEFAULT)
    }

    fn new(path: Option<PathBuf>, policy: AuditPolicy) -> Self {
        Self {
            inner: Arc::new(AuditLogInner {
                path,
                policy,
                io_lock: Mutex::new(()),
            }),
        }
    }

    #[cfg(test)]
    fn at(path: PathBuf, policy: AuditPolicy) -> Self {
        Self::new(Some(path), policy)
    }

    #[cfg(test)]
    pub(crate) fn at_for_test(path: PathBuf) -> Self {
        Self::at(path, AuditPolicy::DEFAULT)
    }

    /// Recover interrupted rotation before accepting requests. Individual task writes remain
    /// best-effort, but startup can surface this result as a loud operational warning.
    pub(crate) fn recover(&self) -> io::Result<AuditRecoveryReport> {
        let Some(path) = self.inner.path.as_deref() else {
            return Ok(AuditRecoveryReport::default());
        };
        let _guard = self
            .inner
            .io_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        recover_at_locked(path, self.inner.policy)
    }

    /// Append one metadata-only line recording that a task was accepted at submit time.
    pub(crate) fn submit(
        &self,
        task_id: &str,
        provider: ProviderKind,
        state: SessionState,
        prompt_bytes: usize,
        attachment_count: usize,
    ) {
        let line = format!(
            "{ts} event=submit task_id={task_id} provider={provider} state={state} prompt_bytes={prompt_bytes} attachments={attachment_count}\n",
            ts = unix_secs(),
            task_id = sanitize_field(task_id),
            provider = sanitize_field(&provider.to_string()),
            state = sanitize_field(&state.to_string()),
        );
        self.append(&line);
    }

    /// Append one metadata-only terminal line. `error_kind` is the stable classifier, never the
    /// operator-facing error message.
    pub(crate) fn terminal(
        &self,
        task_id: &str,
        provider: ProviderKind,
        state: SessionState,
        error_kind: Option<&str>,
        prompt_bytes: usize,
        attachment_count: usize,
    ) {
        let line = format!(
            "{ts} event=terminal task_id={task_id} provider={provider} state={state} error_kind={error_kind} prompt_bytes={prompt_bytes} attachments={attachment_count}\n",
            ts = unix_secs(),
            task_id = sanitize_field(task_id),
            provider = sanitize_field(&provider.to_string()),
            state = sanitize_field(&state.to_string()),
            error_kind = sanitize_field(error_kind.unwrap_or("-")),
        );
        self.append(&line);
    }

    fn append(&self, line: &str) {
        let Some(path) = self.inner.path.as_deref() else {
            return;
        };
        let result = self.append_result(line);
        if let Err(error) = result {
            warn!(path = %path.display(), %error, "audit: could not append daemon audit log");
        }
    }

    fn append_result(&self, line: &str) -> io::Result<()> {
        if !line.ends_with('\n') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "audit record must end with a newline",
            ));
        }
        let Some(path) = self.inner.path.as_deref() else {
            return Ok(());
        };
        let _guard = self
            .inner
            .io_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        append_line_at_locked(path, line, self.inner.policy)
    }
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0)
}

fn append_line_at_locked(path: &Path, line: &str, policy: AuditPolicy) -> io::Result<()> {
    recover_at_locked(path, policy)?;
    let current_len = regular_file_len(path)?.unwrap_or(0);
    if current_len > 0 && current_len.saturating_add(line.len() as u64) > policy.max_bytes {
        archive_live(path)?;
        create_live_if_missing(path)?;
        prune_archives(path, policy.keep_files)?;
    }

    let existed = path.exists();
    let mut options = fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("audit path is not a regular file: {}", path.display()),
        ));
    }
    set_owner_file_permissions(&file)?;
    file.write_all(line.as_bytes())?;
    file.sync_all()?;
    if !existed {
        sync_parent(path)?;
    }
    Ok(())
}

fn recover_at_locked(path: &Path, policy: AuditPolicy) -> io::Result<AuditRecoveryReport> {
    ensure_owner_directory(path)?;
    let mut report = AuditRecoveryReport::default();
    let mut archives = archive_paths(path)?;

    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("audit log is a symlink: {}", path.display()),
            ));
        }
        Ok(metadata) if !metadata.is_file() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("audit log is not a regular file: {}", path.display()),
            ));
        }
        Ok(metadata) => {
            set_owner_path_permissions(path, false)?;
            if metadata.len() > 0 {
                if !file_ends_with_newline(path)? {
                    archive_live(path)?;
                    report.archived_partial_live = true;
                    archives = archive_paths(path)?;
                } else if metadata.len() > policy.max_bytes {
                    archive_live(path)?;
                    report.archived_oversized_live = true;
                    archives = archive_paths(path)?;
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    if !path.exists() && !archives.is_empty() {
        create_live_if_missing(path)?;
        report.recreated_live = true;
    }
    report.pruned_archives = prune_archives(path, policy.keep_files)?;
    Ok(report)
}

fn ensure_owner_directory(path: &Path) -> io::Result<()> {
    let directory = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("audit path has no parent: {}", path.display()),
        )
    })?;
    match fs::symlink_metadata(directory) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "audit directory is not a real directory: {}",
                    directory.display()
                ),
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(directory)?;
            sync_parent(directory)?;
        }
        Err(error) => return Err(error),
    }
    set_owner_path_permissions(directory, true)
}

fn regular_file_len(path: &Path) -> io::Result<Option<u64>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("audit path is not a regular file: {}", path.display()),
            ))
        }
        Ok(metadata) => Ok(Some(metadata.len())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn file_ends_with_newline(path: &Path) -> io::Result<bool> {
    let mut file = File::open(path)?;
    if file.metadata()?.len() == 0 {
        return Ok(true);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0_u8; 1];
    file.read_exact(&mut last)?;
    Ok(last[0] == b'\n')
}

fn archive_live(path: &Path) -> io::Result<PathBuf> {
    regular_file_len(path)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("audit log disappeared before rotation: {}", path.display()),
        )
    })?;
    let directory = path.parent().expect("validated audit parent");
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF-8 audit filename"))?;
    let archive = directory.join(format!(
        "{file_name}{ARCHIVE_MARKER}{:020}-{}",
        unix_nanos(),
        Uuid::new_v4().simple()
    ));
    if archive.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("audit archive collision: {}", archive.display()),
        ));
    }
    fs::rename(path, &archive)?;
    set_owner_path_permissions(&archive, false)?;
    sync_directory(directory)?;
    Ok(archive)
}

fn create_live_if_missing(path: &Path) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.create_new(true).append(true);
    #[cfg(unix)]
    {
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    match options.open(path) {
        Ok(file) => {
            set_owner_file_permissions(&file)?;
            file.sync_all()?;
            sync_parent(path)
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            regular_file_len(path)?;
            set_owner_path_permissions(path, false)
        }
        Err(error) => Err(error),
    }
}

fn archive_paths(path: &Path) -> io::Result<Vec<PathBuf>> {
    let directory = path.parent().expect("validated audit parent");
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF-8 audit filename"))?;
    let prefix = format!("{file_name}{ARCHIVE_MARKER}");
    let mut archives = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with(&prefix) {
            continue;
        }
        let archive = entry.path();
        let metadata = fs::symlink_metadata(&archive)?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("audit archive is not a regular file: {}", archive.display()),
            ));
        }
        set_owner_path_permissions(&archive, false)?;
        archives.push(archive);
    }
    archives.sort_by(|left, right| left.file_name().cmp(&right.file_name()));
    Ok(archives)
}

fn prune_archives(path: &Path, keep_files: usize) -> io::Result<usize> {
    let archives = archive_paths(path)?;
    let prune_count = archives.len().saturating_sub(keep_files);
    for archive in archives.into_iter().take(prune_count) {
        fs::remove_file(archive)?;
    }
    if prune_count > 0 {
        sync_parent(path)?;
    }
    Ok(prune_count)
}

#[cfg(unix)]
fn set_owner_file_permissions(file: &File) -> io::Result<()> {
    file.set_permissions(fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn set_owner_file_permissions(_file: &File) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn set_owner_path_permissions(path: &Path, directory: bool) -> io::Result<()> {
    fs::set_permissions(
        path,
        fs::Permissions::from_mode(if directory { 0o700 } else { 0o600 }),
    )
}

#[cfg(not(unix))]
fn set_owner_path_permissions(_path: &Path, _directory: bool) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> io::Result<()> {
    Ok(())
}

fn sync_parent(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(parent) => sync_directory(parent),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::{NewSession, Registry};
    use std::collections::BTreeSet;

    fn scratch(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "webai-dispatch-audit-{name}-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create audit scratch");
        root
    }

    fn records_across_log_set(path: &Path) -> Vec<String> {
        let mut files = archive_paths(path).expect("list archives");
        if path.exists() {
            files.push(path.to_path_buf());
        }
        let mut records = Vec::new();
        for file in files {
            records.extend(
                fs::read_to_string(file)
                    .expect("read audit file")
                    .lines()
                    .map(str::to_string),
            );
        }
        records
    }

    #[test]
    fn submit_and_terminal_error_write_two_sanitized_content_free_lines() {
        const PROMPT_SECRET: &str = "SUPER_SECRET_PROMPT_TEXT_DO_NOT_LOG";
        const ATTACH_SECRET: &str = "secret-attachment-name.txt";
        const ERROR_MESSAGE_SECRET: &str = "verbose operator error message leaking detail";

        let scratch = scratch("content-free");
        let log_path = scratch.join(AUDIT_FILE_NAME);
        let audit = AuditLog::at(log_path.clone(), AuditPolicy::DEFAULT);

        let registry = Registry::in_memory_with_audit(audit.clone()).expect("in-memory registry");
        let session = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: Some("client-provided-alias-do-not-log".to_string()),
                prompt: PROMPT_SECRET.to_string(),
                attachments: vec![ATTACH_SECRET.to_string()],
                one_shot: true,
                expects_followup: false,
                parent_task_id: None,
            })
            .expect("create session");

        audit.submit(
            &session.id,
            session.provider,
            session.state,
            PROMPT_SECRET.len(),
            1,
        );
        let terminal = registry
            .mark_error(&session.id, "boom-kind", ERROR_MESSAGE_SECRET.to_string())
            .expect("mark error");
        assert_eq!(terminal.state, SessionState::Error);

        let contents = fs::read_to_string(&log_path).expect("read audit log");
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 2, "unexpected audit lines: {contents:?}");
        for marker in [
            PROMPT_SECRET,
            ATTACH_SECRET,
            ERROR_MESSAGE_SECRET,
            "client-provided-alias",
        ] {
            assert!(
                !contents.contains(marker),
                "leaked {marker:?}: {contents:?}"
            );
        }
        assert!(lines[0].contains("event=submit"));
        assert!(lines[0].contains(&format!("task_id={}", session.id)));
        assert!(lines[0].contains("provider=chatgpt"));
        assert!(lines[0].contains(&format!("prompt_bytes={}", PROMPT_SECRET.len())));
        assert!(lines[0].contains("attachments=1"));
        assert!(lines[1].contains("event=terminal"));
        assert!(lines[1].contains("state=error"));
        assert!(lines[1].contains("error_kind=boom-kind"));

        let _ = fs::remove_dir_all(&scratch);
    }

    #[test]
    fn rotation_preserves_every_record_and_bounds_each_file() {
        let root = scratch("rotate-complete");
        let path = root.join(AUDIT_FILE_NAME);
        let policy = AuditPolicy {
            max_bytes: 48,
            keep_files: 16,
        };
        let audit = AuditLog::at(path.clone(), policy);
        let expected: Vec<String> = (0..12).map(|index| format!("record-{index:02}")).collect();
        for record in &expected {
            audit
                .append_result(&format!("{record}\n"))
                .expect("append audit record");
        }

        assert_eq!(records_across_log_set(&path), expected);
        for file in archive_paths(&path)
            .expect("archives")
            .into_iter()
            .chain(std::iter::once(path.clone()))
        {
            assert!(fs::metadata(&file).expect("metadata").len() <= policy.max_bytes);
            #[cfg(unix)]
            assert_eq!(
                fs::metadata(file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn retention_keeps_the_newest_archives_and_live_records() {
        let root = scratch("retention");
        let path = root.join(AUDIT_FILE_NAME);
        let policy = AuditPolicy {
            max_bytes: 16,
            keep_files: 2,
        };
        let audit = AuditLog::at(path.clone(), policy);
        for index in 0..10 {
            audit
                .append_result(&format!("r{index:06}\n"))
                .expect("append");
        }
        assert_eq!(archive_paths(&path).unwrap().len(), 2);
        assert_eq!(
            records_across_log_set(&path),
            (4..10)
                .map(|index| format!("r{index:06}"))
                .collect::<Vec<_>>()
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn startup_recovers_a_rename_completed_before_live_recreation() {
        let root = scratch("rename-recovery");
        let path = root.join(AUDIT_FILE_NAME);
        fs::write(&path, "before-crash\n").unwrap();
        let archive = root.join(format!(
            "{AUDIT_FILE_NAME}{ARCHIVE_MARKER}00000000000000000001-deadbeef"
        ));
        fs::rename(&path, &archive).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&archive, fs::Permissions::from_mode(0o644)).unwrap();

        let audit = AuditLog::at(path.clone(), AuditPolicy::DEFAULT);
        let report = audit.recover().expect("recover rotation");
        assert!(report.recreated_live);
        assert_eq!(fs::read_to_string(&archive).unwrap(), "before-crash\n");
        assert_eq!(fs::read_to_string(&path).unwrap(), "");
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&archive).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn startup_archives_an_incomplete_tail_without_truncating_evidence() {
        let root = scratch("partial-tail");
        let path = root.join(AUDIT_FILE_NAME);
        let original = b"complete\npartial";
        fs::write(&path, original).unwrap();

        let audit = AuditLog::at(path.clone(), AuditPolicy::DEFAULT);
        let report = audit.recover().expect("recover partial tail");
        assert!(report.archived_partial_live);
        assert_eq!(
            fs::read(&archive_paths(&path).unwrap()[0]).unwrap(),
            original
        );
        assert_eq!(fs::read(&path).unwrap(), b"");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn startup_rotates_an_existing_live_log_over_the_new_limit() {
        let root = scratch("oversized-live");
        let path = root.join(AUDIT_FILE_NAME);
        let original = "old-record\n".repeat(20);
        fs::write(&path, &original).unwrap();
        let audit = AuditLog::at(
            path.clone(),
            AuditPolicy {
                max_bytes: 32,
                keep_files: 2,
            },
        );

        let report = audit.recover().expect("recover oversized live log");
        assert!(report.archived_oversized_live);
        assert_eq!(
            fs::read_to_string(&archive_paths(&path).unwrap()[0]).unwrap(),
            original
        );
        assert_eq!(fs::read(&path).unwrap(), b"");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn startup_prunes_only_archives_beyond_the_configured_cap() {
        let root = scratch("startup-prune");
        let path = root.join(AUDIT_FILE_NAME);
        fs::write(&path, "live\n").unwrap();
        for index in 1..=4 {
            fs::write(
                root.join(format!(
                    "{AUDIT_FILE_NAME}{ARCHIVE_MARKER}{index:020}-archive"
                )),
                format!("archive-{index}\n"),
            )
            .unwrap();
        }
        let audit = AuditLog::at(
            path.clone(),
            AuditPolicy {
                max_bytes: 1024,
                keep_files: 2,
            },
        );
        let report = audit.recover().expect("recover retention");
        assert_eq!(report.pruned_archives, 2);
        let names: Vec<String> = archive_paths(&path)
            .unwrap()
            .into_iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(names[0].contains("00000000000000000003"));
        assert!(names[1].contains("00000000000000000004"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn concurrent_append_writes_each_record_exactly_once() {
        let root = scratch("concurrent");
        let path = root.join(AUDIT_FILE_NAME);
        let policy = AuditPolicy {
            max_bytes: 1024 * 1024,
            keep_files: 2,
        };
        let audit = AuditLog::at(path.clone(), policy);
        let mut threads = Vec::new();
        for worker in 0..8 {
            let audit = audit.clone();
            threads.push(std::thread::spawn(move || {
                for index in 0..50 {
                    audit
                        .append_result(&format!("worker-{worker}-{index}\n"))
                        .expect("concurrent append");
                }
            }));
        }
        for thread in threads {
            thread.join().expect("join append worker");
        }
        let records = records_across_log_set(&path);
        assert_eq!(records.len(), 400);
        assert_eq!(records.iter().collect::<BTreeSet<_>>().len(), 400);
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn append_refuses_a_symlinked_live_log() {
        use std::os::unix::fs::symlink;

        let root = scratch("symlink");
        let path = root.join(AUDIT_FILE_NAME);
        let target = root.join("foreign");
        fs::write(&target, "do-not-touch\n").unwrap();
        symlink(&target, &path).unwrap();
        let audit = AuditLog::at(path, AuditPolicy::DEFAULT);
        let error = audit.append_result("new\n").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read_to_string(target).unwrap(), "do-not-touch\n");
        let _ = fs::remove_dir_all(root);
    }
}
