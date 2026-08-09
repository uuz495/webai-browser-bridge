use crate::secret::{
    normalized_parts, SecretHit, StreamOutcome, StreamScanConfig, StreamingSecretScanner,
    EXCLUDED_UPLOAD_PARTS, SECRET_BLOCKING_ENABLED,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::io::{self, Read, Seek};
use std::path::{Path, PathBuf};

pub const MAX_UPLOAD_FILE_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UploadReason {
    NotRegularFile,
    Symlink,
    ExcludedDirectory,
    Archive,
    SecretName,
    SecretPath,
    TooLarge,
    Binary,
    NonUtf8,
    SecretContent,
    SecretScanOverflow,
    Io,
}

#[derive(Debug, thiserror::Error, Clone, Serialize, Deserialize)]
#[error("{message}")]
pub struct UploadError {
    pub reason: UploadReason,
    pub message: String,
    #[serde(default)]
    pub hits: Vec<SecretHit>,
}

impl UploadError {
    fn new(reason: UploadReason, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
            hits: Vec::new(),
        }
    }

    fn with_hits(reason: UploadReason, message: impl Into<String>, hits: Vec<SecretHit>) -> Self {
        Self {
            reason,
            message: message.into(),
            hits,
        }
    }
}

fn display_path(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

pub fn safe_upload_name(name: &str) -> String {
    let base = Path::new(name)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "upload".to_string());
    let mut out = String::with_capacity(base.len());
    for ch in base.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let out = out.trim_matches('.').to_string();
    let out = if out.is_empty() {
        "upload".to_string()
    } else {
        out
    };
    out.chars().take(180).collect()
}

pub fn unique_upload_name(source: &Path, index: usize, used: &mut HashSet<String>) -> String {
    let base_name = source
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "upload".to_string());
    let base = format!("{index:02}-{}", safe_upload_name(&base_name));
    let candidate_path = PathBuf::from(&base);
    let suffix = candidate_path
        .extension()
        .map(|ext| format!(".{}", ext.to_string_lossy()))
        .unwrap_or_default();
    let stem = if suffix.is_empty() {
        base.clone()
    } else {
        base[..base.len() - suffix.len()].to_string()
    };
    let mut candidate = base;
    let mut counter = 2;
    while used.contains(&candidate.to_ascii_lowercase()) {
        candidate = format!("{stem}-{counter}{suffix}");
        counter += 1;
    }
    used.insert(candidate.to_ascii_lowercase());
    candidate
}

pub fn validate_upload_source(
    path: &Path,
    allow_large: bool,
    allow_binary: bool,
    allow_secret_like: bool,
) -> Result<u64, UploadError> {
    validate_upload_source_ext(path, allow_large, allow_binary, allow_secret_like, false)
}

pub fn check_path_not_secret(_path: &Path) -> Result<(), UploadError> {
    Ok(())
}

fn upload_source_is_zip(file: &mut fs::File, len: u64) -> io::Result<bool> {
    let mut prefix = [0_u8; 4];
    let prefix_len = file.read(&mut prefix)?;
    if prefix_len == 4
        && (&prefix == b"PK\x03\x04" || &prefix == b"PK\x05\x06" || &prefix == b"PK\x07\x08")
    {
        return Ok(true);
    }

    let tail_start = len.saturating_sub(65_557);
    file.seek(io::SeekFrom::Start(tail_start))?;
    let mut tail = Vec::with_capacity((len - tail_start).min(65_557) as usize);
    file.read_to_end(&mut tail)?;
    Ok(tail
        .windows(4)
        .any(|window| window == b"PK\x05\x06" || window == b"PK\x01\x02"))
}

/// Validates non-secret upload boundaries. Secret-shaped names, paths, and content are globally
/// allowed; the two legacy secret-policy arguments remain for wire compatibility. Binary, size,
/// symlink, archive, and excluded-directory checks remain enforced.
pub fn validate_upload_source_ext(
    path: &Path,
    allow_large: bool,
    allow_binary: bool,
    allow_secret_like: bool,
    skip_secret_content: bool,
) -> Result<u64, UploadError> {
    // The legacy arguments are intentionally ignored while the global policy is disabled.
    let _ = (allow_secret_like, skip_secret_content);
    let skip_name_path = !SECRET_BLOCKING_ENABLED;
    let skip_content = !SECRET_BLOCKING_ENABLED;
    let path_s = display_path(path);
    let meta = fs::symlink_metadata(path).map_err(|err| {
        UploadError::new(
            UploadReason::NotRegularFile,
            format!("Upload path is not a regular file: {path_s} ({err})"),
        )
    })?;
    if meta.file_type().is_symlink() {
        return Err(UploadError::new(
            UploadReason::Symlink,
            format!("Symlink upload rejected: {path_s}"),
        ));
    }
    if !meta.file_type().is_file() {
        return Err(UploadError::new(
            UploadReason::NotRegularFile,
            format!("Upload path is not a regular file: {path_s}"),
        ));
    }
    let parts = normalized_parts(path);
    if EXCLUDED_UPLOAD_PARTS
        .iter()
        .any(|part| parts.contains(*part))
    {
        return Err(UploadError::new(
            UploadReason::ExcludedDirectory,
            format!("Upload path is inside an excluded directory: {path_s}"),
        ));
    }
    if !skip_name_path {
        check_path_not_secret(path)?;
    }

    let size = meta.len();
    let mut file = fs::File::open(path).map_err(|err| {
        UploadError::new(
            UploadReason::Io,
            format!("Unable to read upload source {path_s}: {err}"),
        )
    })?;

    if upload_source_is_zip(&mut file, size).map_err(|err| {
        UploadError::new(
            UploadReason::Io,
            format!("Unable to read upload source {path_s}: {err}"),
        )
    })? {
        return Err(UploadError::new(
            UploadReason::Archive,
            format!("Archive upload rejected: {path_s}"),
        ));
    }

    if size > MAX_UPLOAD_FILE_BYTES && !allow_large {
        return Err(UploadError::new(
            UploadReason::TooLarge,
            format!("Upload file is too large ({size} bytes > {MAX_UPLOAD_FILE_BYTES}): {path_s}"),
        ));
    }

    file.seek(io::SeekFrom::Start(0)).map_err(|err| {
        UploadError::new(
            UploadReason::Io,
            format!("Unable to read upload source {path_s}: {err}"),
        )
    })?;
    let mut scanner = StreamingSecretScanner::new(StreamScanConfig {
        scan_content: !skip_content,
        ..StreamScanConfig::default()
    });
    let mut buf = vec![0_u8; StreamScanConfig::default().chunk];
    loop {
        let n = file.read(&mut buf).map_err(|err| {
            UploadError::new(
                UploadReason::Io,
                format!("Unable to read upload source {path_s}: {err}"),
            )
        })?;
        if n == 0 {
            break;
        }
        if scanner.update(&buf[..n]).is_err() {
            return Err(UploadError::new(
                UploadReason::SecretScanOverflow,
                format!(
                    "Secret scan overflow rejected in upload: {path_s}. A credential-shaped run exceeded the bounded streaming scanner limit."
                ),
            ));
        }
    }

    let result = scanner.finish();
    if !skip_content {
        match result.outcome {
            StreamOutcome::Hits(hits) => {
                let has_basic = hits.iter().any(|h| h.pattern == "decoded_basic_auth");
                let message = if has_basic {
                    format!(
                        "Secret-looking content rejected in upload: {path_s}. Contains an Authorization: Basic header that decodes to a user:pass credential."
                    )
                } else {
                    format!(
                        "Secret-looking content rejected in upload: {path_s}. Remove credentials/tokens or rerun only with explicitly safe excerpts."
                    )
                };
                return Err(UploadError::with_hits(
                    UploadReason::SecretContent,
                    message,
                    hits,
                ));
            }
            StreamOutcome::Overflow => {
                return Err(UploadError::new(
                    UploadReason::SecretScanOverflow,
                    format!(
                        "Secret scan overflow rejected in upload: {path_s}. A credential-shaped run exceeded the bounded streaming scanner limit."
                    ),
                ));
            }
            StreamOutcome::Clean => {}
        }
    }
    if result.saw_nul && !allow_binary {
        return Err(UploadError::new(
            UploadReason::Binary,
            format!("Binary upload rejected: {path_s}"),
        ));
    }
    if result.non_utf8 && !allow_binary {
        return Err(UploadError::new(
            UploadReason::NonUtf8,
            format!("Non-UTF-8/binary upload rejected: {path_s}"),
        ));
    }
    Ok(size)
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut digest = Sha256::new();
    let mut buf = [0_u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
    }
    Ok(format!("{:x}", digest.finalize()))
}
