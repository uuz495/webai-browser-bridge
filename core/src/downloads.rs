use crate::archive_digest::{digest_path, PathDigest};
use crate::provider::ProviderKind;
use crate::registry::{NewArchiveOutboxEntry, Registry, RegistryError};
use crate::session::{SessionRecord, SessionState};
use chrono::{DateTime, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

#[derive(Debug, thiserror::Error)]
pub enum DownloadError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("registry error: {0}")]
    Registry(#[from] RegistryError),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadClassification {
    pub source_path: PathBuf,
    pub archived_path: Option<PathBuf>,
    pub matched_task_id: Option<String>,
    pub moved: bool,
    pub note: String,
}

#[derive(Debug, Clone)]
pub struct DownloadsClassifier {
    downloads_dir: PathBuf,
    archive_dir: PathBuf,
    registry: Option<Arc<Registry>>,
}

impl DownloadsClassifier {
    pub fn new(downloads_dir: PathBuf, archive_dir: PathBuf) -> Self {
        Self {
            downloads_dir,
            archive_dir,
            registry: None,
        }
    }

    pub fn with_registry(
        downloads_dir: PathBuf,
        archive_dir: PathBuf,
        registry: Arc<Registry>,
    ) -> Self {
        Self {
            downloads_dir,
            archive_dir,
            registry: Some(registry),
        }
    }

    pub fn downloads_dir(&self) -> &PathBuf {
        &self.downloads_dir
    }

    pub fn archive_dir(&self) -> &PathBuf {
        &self.archive_dir
    }

    pub fn classify_once(&self) -> Vec<DownloadClassification> {
        match self.try_classify_once() {
            Ok(items) => items,
            Err(err) => vec![DownloadClassification {
                source_path: self.downloads_dir.clone(),
                archived_path: None,
                matched_task_id: None,
                moved: false,
                note: format!("classification failed: {err}"),
            }],
        }
    }

    pub fn try_classify_once(&self) -> Result<Vec<DownloadClassification>, DownloadError> {
        let sessions = match &self.registry {
            Some(registry) => collect_session_windows(registry)?,
            None => Vec::new(),
        };
        let mut out = Vec::new();
        let entries = match fs::read_dir(&self.downloads_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(err) => return Err(err.into()),
        };

        for entry in entries {
            let entry = entry?;
            let source_path = entry.path();
            if !is_zip_path(&source_path) {
                continue;
            }
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(err) => {
                    out.push(DownloadClassification {
                        source_path,
                        archived_path: None,
                        matched_task_id: None,
                        moved: false,
                        note: format!("could not stat file: {err}"),
                    });
                    continue;
                }
            };
            if !metadata.is_file() {
                continue;
            }
            let mtime = metadata.modified().unwrap_or_else(|_| SystemTime::now());
            let filename = source_path
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or_default()
                .to_string();
            match match_download_whitelist(&filename, mtime, &sessions) {
                WhitelistMatch::Matched { task_id, provider } => {
                    let archive_dir = self.archive_dir.join(provider.to_string()).join(&task_id);
                    fs::create_dir_all(&archive_dir)?;
                    let archived_path = unique_archive_path(&archive_dir.join(&filename));
                    let digest = copy_file_verified(&source_path, &archived_path)?;
                    if let Some(registry) = &self.registry {
                        let records = vec![NewArchiveOutboxEntry {
                            kind: "download".to_string(),
                            source_path: source_path.to_string_lossy().to_string(),
                            archived_path: archived_path.to_string_lossy().to_string(),
                            content_bytes: digest.content_bytes,
                            sha256: digest.sha256,
                        }];
                        registry.prepare_archive_outbox(&task_id, "download", &records)?;
                        registry.commit_archive_outbox(&task_id, "download", false)?;
                    }
                    fs::remove_file(&source_path)?;
                    if let Some(registry) = &self.registry {
                        registry.complete_archive_outbox(&task_id, "download")?;
                    }
                    out.push(DownloadClassification {
                        source_path,
                        archived_path: Some(archived_path),
                        matched_task_id: Some(task_id),
                        moved: true,
                        note: "matched whitelisted runner artifact".to_string(),
                    });
                }
                WhitelistMatch::Ambiguous => out.push(DownloadClassification {
                    source_path,
                    archived_path: None,
                    matched_task_id: None,
                    moved: false,
                    note: "ambiguous matching session; left in Downloads".to_string(),
                }),
                WhitelistMatch::NoMatch => out.push(DownloadClassification {
                    source_path,
                    archived_path: None,
                    matched_task_id: None,
                    moved: false,
                    note: "no whitelist match; left in Downloads".to_string(),
                }),
            }
        }
        Ok(out)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadSessionWindow {
    pub task_id: String,
    pub provider: ProviderKind,
    pub started_at: SystemTime,
    pub finished_at: SystemTime,
    pub explicit_names: Vec<String>,
    pub expected_names: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WhitelistMatch {
    NoMatch,
    Ambiguous,
    Matched {
        task_id: String,
        provider: ProviderKind,
    },
}

pub fn match_download_whitelist(
    filename: &str,
    mtime: SystemTime,
    sessions: &[DownloadSessionWindow],
) -> WhitelistMatch {
    if !filename.to_ascii_lowercase().ends_with(".zip") {
        return WhitelistMatch::NoMatch;
    }

    let mut matched: Vec<(&str, ProviderKind)> = Vec::new();
    for session in sessions {
        let explicit = session
            .explicit_names
            .iter()
            .any(|expected| implementation_zip_name_matches(filename, expected));
        let expected_in_window = in_window(mtime, session.started_at, session.finished_at)
            && session
                .expected_names
                .iter()
                .any(|expected| implementation_zip_name_matches(filename, expected));
        let canonical_in_window = in_window(mtime, session.started_at, session.finished_at)
            && is_runner_implementation_zip_name(filename);

        if explicit || expected_in_window || canonical_in_window {
            matched.push((&session.task_id, session.provider));
        }
    }

    matched.sort_by(|a, b| a.0.cmp(b.0));
    matched.dedup();
    match matched.as_slice() {
        [] => WhitelistMatch::NoMatch,
        [(task_id, provider)] => WhitelistMatch::Matched {
            task_id: (*task_id).to_string(),
            provider: *provider,
        },
        _ => WhitelistMatch::Ambiguous,
    }
}

pub fn is_runner_implementation_zip_name(filename: &str) -> bool {
    let lower = filename.to_ascii_lowercase();
    if lower == "implemented-output.zip" {
        return true;
    }
    if let Some(suffix) = lower
        .strip_prefix("implemented-output-")
        .and_then(|value| value.strip_suffix(".zip"))
    {
        return suffix.parse::<u32>().map(|n| n >= 2).unwrap_or(false);
    }
    is_timestamped_output_zip_name(filename)
}

pub fn implementation_zip_name_matches(actual_name: &str, expected_name: &str) -> bool {
    let expected = basename(expected_name);
    let actual = basename(actual_name);
    if expected.is_empty() || actual.is_empty() {
        return false;
    }
    if actual == expected {
        return true;
    }
    let Some(stem) = expected.strip_suffix(".zip") else {
        return false;
    };
    let Some(actual_stem) = actual.strip_suffix(".zip") else {
        return false;
    };
    let suffixed_prefix = format!("{stem}-");
    if let Some(suffix) = actual_stem.strip_prefix(suffixed_prefix.as_str()) {
        return suffix.parse::<u32>().map(|n| n >= 2).unwrap_or(false);
    }
    false
}

fn collect_session_windows(
    registry: &Registry,
) -> Result<Vec<DownloadSessionWindow>, DownloadError> {
    let mut sessions = Vec::new();
    for state in [
        SessionState::Running,
        SessionState::Cancelled,
        SessionState::Done,
        SessionState::Error,
        SessionState::Confirmed,
    ] {
        sessions.extend(registry.list(1000, None, Some(state))?);
    }
    Ok(sessions
        .iter()
        .filter_map(session_window_from_record)
        .collect())
}

fn session_window_from_record(session: &SessionRecord) -> Option<DownloadSessionWindow> {
    if !session.provider.is_web() {
        return None;
    }
    let started_at = parse_session_time(
        session
            .started_at
            .as_deref()
            .unwrap_or(session.queued_at.as_str()),
    )?;
    let mut finished_at = session
        .completed_at
        .as_deref()
        .and_then(parse_session_time)
        .or_else(|| parse_session_time(&session.updated_at))
        .unwrap_or_else(SystemTime::now);
    if finished_at < started_at {
        finished_at = started_at + Duration::from_secs(1);
    }

    let mut explicit_names = BTreeSet::new();
    let mut expected_names = BTreeSet::new();
    if let Some(out_dir) = session.out_dir.as_ref().map(PathBuf::from) {
        collect_status_names(&out_dir, &mut explicit_names, &mut expected_names);
        collect_warning_names(&out_dir, &mut explicit_names);
    }

    Some(DownloadSessionWindow {
        task_id: session.id.clone(),
        provider: session.provider,
        started_at,
        finished_at,
        explicit_names: explicit_names.into_iter().collect(),
        expected_names: expected_names.into_iter().collect(),
    })
}

fn collect_status_names(
    out_dir: &Path,
    explicit_names: &mut BTreeSet<String>,
    expected_names: &mut BTreeSet<String>,
) {
    let Ok(raw) = fs::read_to_string(out_dir.join("status.json")) else {
        return;
    };
    let Ok(value) = serde_json::from_str::<JsonValue>(&raw) else {
        return;
    };
    if let Some(downloads) = value.get("downloads") {
        collect_zip_strings(downloads, explicit_names);
    }
    if let Some(artifact) = value.get("implementation_artifact") {
        if let Some(expected) = artifact.get("expected").and_then(JsonValue::as_str) {
            expected_names.insert(basename(expected));
        }
        if let Some(actual) = artifact.get("actual").and_then(JsonValue::as_str) {
            explicit_names.insert(basename(actual));
        }
    }
}

fn collect_warning_names(out_dir: &Path, explicit_names: &mut BTreeSet<String>) {
    let Ok(raw) = fs::read_to_string(out_dir.join("warnings.jsonl")) else {
        return;
    };
    for line in raw.lines() {
        if let Ok(value) = serde_json::from_str::<JsonValue>(line) {
            collect_zip_strings(&value, explicit_names);
        }
    }
}

fn collect_zip_strings(value: &JsonValue, out: &mut BTreeSet<String>) {
    match value {
        JsonValue::String(value) => {
            let name = basename(value);
            if name.to_ascii_lowercase().ends_with(".zip") {
                out.insert(name);
            }
        }
        JsonValue::Array(values) => {
            for value in values {
                collect_zip_strings(value, out);
            }
        }
        JsonValue::Object(values) => {
            for value in values.values() {
                collect_zip_strings(value, out);
            }
        }
        _ => {}
    }
}

fn parse_session_time(raw: &str) -> Option<SystemTime> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&Utc).into());
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S") {
        return Some(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc).into());
    }
    None
}

fn in_window(value: SystemTime, start: SystemTime, end: SystemTime) -> bool {
    value >= start && value <= end
}

fn is_timestamped_output_zip_name(filename: &str) -> bool {
    let Some(stem) = filename.strip_suffix(".zip") else {
        return false;
    };
    let mut parts = stem.rsplit('-');
    let tail = parts.next().unwrap_or_default();
    let (minute, date, round_part) = if tail.len() == 4 && tail.chars().all(|c| c.is_ascii_digit())
    {
        (
            tail,
            parts.next().unwrap_or_default(),
            parts.next().unwrap_or_default(),
        )
    } else if tail.parse::<u32>().map(|n| n >= 2).unwrap_or(false) {
        (
            parts.next().unwrap_or_default(),
            parts.next().unwrap_or_default(),
            parts.next().unwrap_or_default(),
        )
    } else {
        return false;
    };
    if date.len() != 8
        || minute.len() != 4
        || !date.chars().all(|c| c.is_ascii_digit())
        || !minute.chars().all(|c| c.is_ascii_digit())
    {
        return false;
    }
    let Some(round_digits) = round_part.strip_prefix('r') else {
        return false;
    };
    !round_digits.is_empty()
        && round_digits.chars().all(|c| c.is_ascii_digit())
        && stem
            .split("-r")
            .next()
            .map(|slug| {
                let mut chars = slug.chars();
                chars
                    .next()
                    .map(|c| c.is_ascii_alphanumeric())
                    .unwrap_or(false)
                    && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            })
            .unwrap_or(false)
}

fn basename(value: &str) -> String {
    Path::new(value)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(value)
        .to_string()
}

fn is_zip_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("zip"))
        .unwrap_or(false)
}

fn unique_archive_path(preferred: &Path) -> PathBuf {
    if !preferred.exists() {
        return preferred.to_path_buf();
    }
    let parent = preferred.parent().unwrap_or_else(|| Path::new("."));
    let stem = preferred
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("artifact");
    let ext = preferred
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| format!(".{value}"))
        .unwrap_or_default();
    for idx in 2..10_000 {
        let candidate = parent.join(format!("{stem}-{idx}{ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    preferred.to_path_buf()
}

fn copy_file_verified(source: &Path, dest: &Path) -> Result<PathDigest, DownloadError> {
    let source_digest = digest_path(source)?;
    let temp = dest.with_extension("tmp-webai-download");
    if temp.exists() {
        fs::remove_file(&temp)?;
    }
    fs::copy(source, &temp)?;
    if digest_path(&temp)? != source_digest {
        return Err(std::io::Error::other(format!(
            "download archive digest verification failed for copied file {}",
            dest.display()
        ))
        .into());
    }
    fs::rename(&temp, dest)?;
    if digest_path(dest)? != source_digest {
        return Err(std::io::Error::other(format!(
            "download archive digest verification failed after rename {}",
            dest.display()
        ))
        .into());
    }
    Ok(source_digest)
}

#[cfg(test)]
mod tests {
    use super::{
        is_runner_implementation_zip_name, match_download_whitelist, DownloadSessionWindow,
        WhitelistMatch,
    };
    use crate::provider::ProviderKind;
    use std::time::{Duration, SystemTime};

    fn window(task_id: &str, start: SystemTime, end: SystemTime) -> DownloadSessionWindow {
        DownloadSessionWindow {
            task_id: task_id.to_string(),
            provider: ProviderKind::Chatgpt,
            started_at: start,
            finished_at: end,
            explicit_names: Vec::new(),
            expected_names: Vec::new(),
        }
    }

    #[test]
    fn recognizes_runner_zip_names_only() {
        assert!(is_runner_implementation_zip_name("implemented-output.zip"));
        assert!(is_runner_implementation_zip_name(
            "implemented-output-2.zip"
        ));
        assert!(is_runner_implementation_zip_name(
            "webai-m2-r1-20260618-1326.zip"
        ));
        assert!(is_runner_implementation_zip_name(
            "webai-m2-r1-20260618-1326-2.zip"
        ));
        assert!(!is_runner_implementation_zip_name("family-photos.zip"));
        assert!(!is_runner_implementation_zip_name(
            "webai-m2-rx-20260618-1326.zip"
        ));
    }

    #[test]
    fn whitelist_matches_canonical_zip_inside_single_session_window() {
        let start = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        let end = SystemTime::UNIX_EPOCH + Duration::from_secs(200);
        let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(150);
        assert_eq!(
            match_download_whitelist(
                "webai-m2-r1-20260618-1326.zip",
                mtime,
                &[window("task-a", start, end)]
            ),
            WhitelistMatch::Matched {
                task_id: "task-a".to_string(),
                provider: ProviderKind::Chatgpt,
            }
        );
    }

    #[test]
    fn whitelist_leaves_unrelated_or_ambiguous_zips() {
        let start = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        let end = SystemTime::UNIX_EPOCH + Duration::from_secs(200);
        let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(150);
        assert_eq!(
            match_download_whitelist("family-photos.zip", mtime, &[window("task-a", start, end)]),
            WhitelistMatch::NoMatch
        );
        assert_eq!(
            match_download_whitelist(
                "webai-m2-r1-20260618-1326.zip",
                mtime,
                &[window("task-a", start, end), window("task-b", start, end)]
            ),
            WhitelistMatch::Ambiguous
        );
    }
}
