use crate::secret::{
    scan_text_for_secrets, SecretHit, StreamOutcome, StreamScanConfig, StreamingSecretScanner,
    EXCLUDED_UPLOAD_PARTS, SECRET_BLOCKING_ENABLED,
};
use crate::upload::{check_path_not_secret, UploadReason};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::ffi::CString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
#[cfg(windows)]
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use unicode_normalization::UnicodeNormalization;
use zip::read::ZipArchive;
use zip::result::ZipError;
use zip::write::{SimpleFileOptions, ZipWriter};
use zip::CompressionMethod;

pub const MAX_MEMBER_COUNT: usize = 5000;
// Match ChatGPT's decimal 512 MB per-file ceiling. Keep this tied to the
// provider limit so the gate does not impose a smaller hidden member cap.
pub const MAX_MEMBER_BYTES: u64 = PROVIDER_FILE_CEILING;
pub const TOTAL_UNCOMPRESSED_SOURCE: u64 = 1_000_000_000;
pub const GENERATED_ARCHIVE_CEILING: u64 = 480_000_000;
pub const REQUEST_TOTAL_HEADROOM: u64 = 32_000_000;
pub const PROVIDER_FILE_CEILING: u64 = 512_000_000;
pub const MANIFEST_NAME: &str = ".webai-archive-manifest.json";

const _: () = assert!(GENERATED_ARCHIVE_CEILING + REQUEST_TOTAL_HEADROOM == PROVIDER_FILE_CEILING);
const _: () = assert!(GENERATED_ARCHIVE_CEILING < PROVIDER_FILE_CEILING);

const ARCHIVE_CEILING_ERROR: &str = "generated archive ceiling exceeded";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackRequest {
    pub root: PathBuf,
    pub members: Vec<String>,
    pub out_path: PathBuf,
}

/// Controls only content classification while the gate builds a canonical archive. Path safety,
/// file identity, size limits, hashing, the manifest, and canonical ZIP layout are always enforced.
/// `SecretSafePreserveBinary` is retained as the Autopilot project-snapshot wire policy name;
/// secret blocking is globally disabled, while ordinary binary/non-UTF-8 project assets remain
/// preserved.
/// `Preserve` is for an internally selected source tree whose content policy is decided later at
/// the exact browser-profile upload boundary; it is intentionally not exposed by the gate CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveContentPolicy {
    Enforce,
    SecretSafePreserveBinary,
    Preserve,
}

impl ArchiveContentPolicy {
    fn enforce_secret_policy(self) -> bool {
        !matches!(self, Self::Preserve)
    }

    fn enforce_text_policy(self) -> bool {
        matches!(self, Self::Enforce)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackResult {
    pub path: PathBuf,
    pub archive_sha256: String,
    pub bytes: u64,
    pub member_count: usize,
    pub total_uncompressed: u64,
    pub manifest: Vec<ManifestEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
// Phase 4 round-3 (B1): reject unknown JSON fields so a forged manifest cannot carry plaintext in an
// ignored/extra field that the verifier never content-scans.
#[serde(deny_unknown_fields)]
pub struct ManifestEntry {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PackFailureReason {
    MemberCountExceeded,
    EmptyName,
    AbsoluteName,
    DrivePrefix,
    Traversal,
    GitPath,
    ExcludedDirectory,
    ReservedManifestName,
    DuplicateName,
    CaseFoldCollision,
    UnicodeCollision,
    SecretName,
    SecretPath,
    Root,
    OutputParent,
    OutputExists,
    Symlink,
    NotRegularFile,
    MemberTooLarge,
    TotalUncompressedExceeded,
    ArchiveCeilingExceeded,
    SecretContent,
    SecretScanOverflow,
    NonUtf8,
    Binary,
    Toctou,
    VerifyFailed,
    Io,
}

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[error("{message}")]
pub struct PackError {
    pub reason: PackFailureReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member: Option<String>,
    pub message: String,
    #[serde(default)]
    pub hits: Vec<SecretHit>,
}

impl PackError {
    fn new(reason: PackFailureReason, member: Option<String>, message: impl Into<String>) -> Self {
        Self {
            reason,
            member,
            message: message.into(),
            hits: Vec::new(),
        }
    }

    fn with_hits(
        reason: PackFailureReason,
        member: Option<String>,
        message: impl Into<String>,
        hits: Vec<SecretHit>,
    ) -> Self {
        Self {
            reason,
            member,
            message: message.into(),
            hits,
        }
    }
}

#[cfg(any(test, debug_assertions))]
#[derive(Debug, Clone, Default)]
pub struct ArchiveTestOptions {
    pub max_member_bytes: Option<u64>,
    pub total_uncompressed_source: Option<u64>,
    pub generated_archive_ceiling: Option<u64>,
    pub toctou_member: Option<String>,
    pub corrupt_after_close: bool,
    pub truncate_after_close: bool,
    pub substitute_after_close: bool,
}

#[cfg(any(test, debug_assertions))]
#[derive(Debug, Clone, Default)]
struct ArchiveTestState {
    options: ArchiveTestOptions,
}

#[cfg(any(test, debug_assertions))]
thread_local! {
    static ARCHIVE_TEST_STATE: std::cell::RefCell<ArchiveTestState> =
        std::cell::RefCell::new(ArchiveTestState::default());
}

#[cfg(any(test, debug_assertions))]
pub struct ArchiveTestGuard {
    previous: Option<ArchiveTestState>,
}

#[cfg(any(test, debug_assertions))]
pub fn set_archive_test_options(options: ArchiveTestOptions) -> ArchiveTestGuard {
    let previous = ARCHIVE_TEST_STATE.with(|state| {
        let mut state = state.borrow_mut();
        let previous = state.clone();
        state.options = options;
        previous
    });
    ArchiveTestGuard {
        previous: Some(previous),
    }
}

#[cfg(any(test, debug_assertions))]
impl Drop for ArchiveTestGuard {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            ARCHIVE_TEST_STATE.with(|state| *state.borrow_mut() = previous);
        }
    }
}

#[cfg(any(test, debug_assertions))]
fn test_options() -> ArchiveTestOptions {
    ARCHIVE_TEST_STATE.with(|state| state.borrow().options.clone())
}

fn max_member_bytes() -> u64 {
    #[cfg(any(test, debug_assertions))]
    {
        if let Some(value) = test_options().max_member_bytes {
            return value;
        }
    }
    MAX_MEMBER_BYTES
}

fn total_uncompressed_source() -> u64 {
    #[cfg(any(test, debug_assertions))]
    {
        if let Some(value) = test_options().total_uncompressed_source {
            return value;
        }
    }
    TOTAL_UNCOMPRESSED_SOURCE
}

fn generated_archive_ceiling() -> u64 {
    #[cfg(any(test, debug_assertions))]
    {
        if let Some(value) = test_options().generated_archive_ceiling {
            return value;
        }
    }
    GENERATED_ARCHIVE_CEILING
}

pub fn pack_archive(request: PackRequest) -> Result<PackResult, PackError> {
    pack_archive_with_content_policy(request, ArchiveContentPolicy::Enforce)
}

pub fn pack_archive_with_content_policy(
    request: PackRequest,
    content_policy: ArchiveContentPolicy,
) -> Result<PackResult, PackError> {
    let out_path = request.out_path.clone();
    let mut output_created = false;
    let result = pack_archive_inner(request, content_policy, &mut output_created);
    if result.is_err() && output_created {
        let _ = fs::remove_file(&out_path);
    }
    result
}

#[derive(Debug, Clone)]
struct ValidatedMember {
    #[cfg(unix)]
    name: String,
    norm: String,
    #[cfg(unix)]
    parts: Vec<CString>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    size: u64,
    ino: u64,
    dev: u64,
    mtime_sec: i64,
    mtime_ns: i64,
    ctime_sec: i64,
    ctime_ns: i64,
    nlink: u64,
}

impl FileIdentity {
    #[cfg(unix)]
    fn from_metadata(metadata: &Metadata) -> Self {
        Self {
            size: metadata.len(),
            ino: metadata.ino(),
            dev: metadata.dev(),
            // Full second + subsecond components: `*_nsec()` alone is only the
            // 0..1e9 fractional part, so two files a whole second apart could
            // otherwise share an identity.
            mtime_sec: metadata.mtime(),
            mtime_ns: metadata.mtime_nsec(),
            ctime_sec: metadata.ctime(),
            ctime_ns: metadata.ctime_nsec(),
            nlink: metadata.nlink(),
        }
    }

    #[cfg(windows)]
    fn from_metadata(metadata: &Metadata) -> Self {
        Self {
            size: metadata.len(),
            ino: u64::from(metadata.file_attributes()),
            dev: 0,
            mtime_sec: metadata.last_write_time() as i64,
            mtime_ns: 0,
            ctime_sec: metadata.creation_time() as i64,
            ctime_ns: 0,
            nlink: 0,
        }
    }
}

#[cfg(unix)]
type ArchiveRoot = File;

#[cfg(windows)]
struct ArchiveRoot {
    canonical: PathBuf,
}

fn pack_archive_inner(
    request: PackRequest,
    content_policy: ArchiveContentPolicy,
    output_created: &mut bool,
) -> Result<PackResult, PackError> {
    let members = validate_members(&request.members, content_policy.enforce_secret_policy())?;
    validate_output_parent(&request.out_path)?;

    let root = open_archive_root(&request.root)?;

    let out_file = create_output_file(&request.out_path)?;
    *output_created = true;
    let writer = CountingWriter::new(out_file, generated_archive_ceiling());
    let mut zip = ZipWriter::new(writer);
    // Phase 4 round-7: pin a FIXED gate-canonical DOS timestamp (1980-01-01 00:00:00 = the zip
    // default) into every member. A variable wall-clock timestamp the verifier cannot
    // gate-canonicalize would be an attacker-controllable metadata carrier (a forger can set any
    // valid DOS datetime in local+central and still pass a local==central check). The verifier now
    // asserts the exact default value, so a fixed packer timestamp is the convergent closure.
    let gate_modified = zip::DateTime::default();
    let manifest_options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .unix_permissions(0o600)
        .last_modified_time(gate_modified);

    let mut manifest = Vec::with_capacity(members.len());
    let mut total_uncompressed = 0_u64;
    for member in &members {
        let member_options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .unix_permissions(0o600)
            .last_modified_time(gate_modified);
        let entry = pack_one_member(
            &root,
            &request.root,
            member,
            &mut zip,
            member_options,
            &mut total_uncompressed,
            content_policy,
        )?;
        manifest.push(entry);
    }

    let manifest_json = serde_json::to_vec_pretty(&manifest).map_err(|err| {
        PackError::new(
            PackFailureReason::Io,
            None,
            format!("Unable to encode archive manifest: {err}"),
        )
    })?;
    zip.start_file(MANIFEST_NAME, manifest_options)
        .map_err(zip_write_error(None, "Unable to add archive manifest"))?;
    zip.write_all(&manifest_json)
        .map_err(io_write_error(None, "Unable to write archive manifest"))?;

    let writer = zip
        .finish()
        .map_err(zip_write_error(None, "Unable to finish archive"))?;
    let archive_bytes = writer.bytes_written();
    writer
        .sync_all()
        .map_err(io_write_error(None, "Unable to sync archive"))?;
    // Capture the identity of the file WE wrote (from our own still-open fd)
    // before closing it. Verification re-stats the reopened path against this
    // and compares the archive manifest to the scanned `manifest`, so a same-uid
    // caller cannot substitute a self-consistent zip between drop and reopen and
    // have its un-scanned members accepted (ctime is unforgeable).
    let output_identity = FileIdentity::from_metadata(&writer.inner.metadata().map_err(|err| {
        PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            format!(
                "Unable to stat archive output before verification {}: {err}",
                request.out_path.display()
            ),
        )
    })?);
    drop(writer);

    test_after_archive_close(&request.out_path);

    let verified = verify_archive(&request.out_path, archive_bytes, output_identity, &manifest)?;
    Ok(PackResult {
        path: request.out_path,
        archive_sha256: verified.sha256,
        bytes: verified.bytes,
        member_count: verified.manifest.len(),
        total_uncompressed: verified.total_uncompressed,
        manifest: verified.manifest,
    })
}

#[cfg(unix)]
fn open_archive_root(path: &Path) -> Result<ArchiveRoot, PackError> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|err| {
            PackError::new(
                PackFailureReason::Root,
                None,
                format!("Unable to open archive root {}: {err}", path.display()),
            )
        })
}

#[cfg(windows)]
fn open_archive_root(path: &Path) -> Result<ArchiveRoot, PackError> {
    let metadata = fs::symlink_metadata(path).map_err(|err| {
        PackError::new(
            PackFailureReason::Root,
            None,
            format!("Unable to inspect archive root {}: {err}", path.display()),
        )
    })?;
    if !metadata.is_dir() || is_windows_reparse_point(&metadata) {
        return Err(PackError::new(
            PackFailureReason::Root,
            None,
            format!("Archive root is not a real directory: {}", path.display()),
        ));
    }
    let canonical = fs::canonicalize(path).map_err(|err| {
        PackError::new(
            PackFailureReason::Root,
            None,
            format!(
                "Unable to canonicalize archive root {}: {err}",
                path.display()
            ),
        )
    })?;
    Ok(ArchiveRoot { canonical })
}

fn create_output_file(path: &Path) -> Result<File, PackError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .mode(0o600);
    #[cfg(windows)]
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    options.open(path).map_err(|err| {
        let reason = if err.kind() == io::ErrorKind::AlreadyExists {
            PackFailureReason::OutputExists
        } else {
            PackFailureReason::Io
        };
        PackError::new(
            reason,
            None,
            format!("Unable to create archive output {}: {err}", path.display()),
        )
    })
}

fn validate_output_parent(path: &Path) -> Result<(), PackError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let metadata = fs::symlink_metadata(parent).map_err(|err| {
        PackError::new(
            PackFailureReason::OutputParent,
            None,
            format!(
                "Archive output parent is not a gate-owned directory: {} ({err})",
                parent.display()
            ),
        )
    })?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
        return Err(PackError::new(
            PackFailureReason::OutputParent,
            None,
            format!(
                "Archive output parent is not a gate-owned directory: {}",
                parent.display()
            ),
        ));
    }
    #[cfg(unix)]
    if metadata.uid() != unsafe { libc::geteuid() } {
        return Err(PackError::new(
            PackFailureReason::OutputParent,
            None,
            format!(
                "Archive output parent is not owned by the gate user: {}",
                parent.display()
            ),
        ));
    }
    #[cfg(windows)]
    if is_windows_reparse_point(&metadata) {
        return Err(PackError::new(
            PackFailureReason::OutputParent,
            None,
            format!(
                "Archive output parent is a Windows reparse point: {}",
                parent.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
#[cfg(windows)]
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

#[cfg(windows)]
fn is_windows_reparse_point(metadata: &Metadata) -> bool {
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

fn validate_members(
    members: &[String],
    enforce_content_policy: bool,
) -> Result<Vec<ValidatedMember>, PackError> {
    if members.len() > MAX_MEMBER_COUNT {
        return Err(PackError::new(
            PackFailureReason::MemberCountExceeded,
            None,
            format!(
                "Archive member count exceeds limit ({} > {MAX_MEMBER_COUNT})",
                members.len()
            ),
        ));
    }

    let mut seen: HashMap<String, String> = HashMap::new();
    // Phase 4 fix A: reserve the gate manifest's canonical key so a member colliding with it
    // (case-fold / Unicode alias like ".WEBAI-ARCHIVE-MANIFEST.JSON") is rejected — otherwise the
    // packer would write both it and the real manifest, colliding on case-insensitive extractors.
    seen.insert(
        canonical_member_key(MANIFEST_NAME),
        MANIFEST_NAME.to_string(),
    );
    let mut out = Vec::with_capacity(members.len());
    for name in members {
        let member = validate_member_name(name, enforce_content_policy)?;
        let key = canonical_member_key(&member.norm);
        if let Some(previous) = seen.get(&key) {
            let reason = collision_reason(previous, &member.norm);
            return Err(PackError::new(
                reason,
                Some(member.norm.clone()),
                format!(
                    "Archive member name collides with another requested member: {} conflicts with {}",
                    member.norm, previous
                ),
            ));
        }
        seen.insert(key, member.norm.clone());
        out.push(member);
    }
    Ok(out)
}

fn validate_member_name(
    name: &str,
    enforce_content_policy: bool,
) -> Result<ValidatedMember, PackError> {
    let norm = name.replace('\\', "/");
    if norm.is_empty() {
        return Err(member_name_error(
            PackFailureReason::EmptyName,
            name,
            "Archive member name is empty",
        ));
    }
    if norm.contains('\0') {
        return Err(member_name_error(
            PackFailureReason::EmptyName,
            name,
            "Archive member name contains NUL",
        ));
    }
    if norm.starts_with('/') {
        return Err(member_name_error(
            PackFailureReason::AbsoluteName,
            name,
            format!("Absolute archive member name rejected: {name}"),
        ));
    }
    if has_windows_drive_prefix(&norm) {
        return Err(member_name_error(
            PackFailureReason::DrivePrefix,
            name,
            format!("Windows drive-prefixed archive member rejected: {name}"),
        ));
    }
    if norm == MANIFEST_NAME {
        return Err(member_name_error(
            PackFailureReason::ReservedManifestName,
            name,
            format!("Reserved archive manifest name rejected: {name}"),
        ));
    }

    let mut has_part = false;
    #[cfg(unix)]
    let mut parts = Vec::new();
    for component in Path::new(&norm).components() {
        match component {
            Component::Normal(part) => {
                has_part = true;
                let part_s = part.to_string_lossy();
                let lower = part_s.to_ascii_lowercase();
                if matches!(lower.as_str(), ".git" | ".hg" | ".svn") {
                    return Err(member_name_error(
                        PackFailureReason::GitPath,
                        name,
                        format!("Archive member touches VCS metadata: {name}"),
                    ));
                }
                if enforce_content_policy && EXCLUDED_UPLOAD_PARTS.contains(&lower.as_str()) {
                    return Err(member_name_error(
                        PackFailureReason::ExcludedDirectory,
                        name,
                        format!("Archive member is inside an excluded directory: {name}"),
                    ));
                }
                #[cfg(unix)]
                parts.push(CString::new(part.as_bytes()).map_err(|_| {
                    member_name_error(
                        PackFailureReason::EmptyName,
                        name,
                        "Archive member name contains NUL",
                    )
                })?);
            }
            Component::ParentDir => {
                return Err(member_name_error(
                    PackFailureReason::Traversal,
                    name,
                    format!("Archive member traversal rejected: {name}"),
                ));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(member_name_error(
                    PackFailureReason::AbsoluteName,
                    name,
                    format!("Absolute archive member name rejected: {name}"),
                ));
            }
            Component::CurDir => {}
        }
    }
    if !has_part {
        return Err(member_name_error(
            PackFailureReason::EmptyName,
            name,
            format!("Archive member name has no file component: {name}"),
        ));
    }
    if name.contains('\\') {
        return Err(member_name_error(
            PackFailureReason::Traversal,
            name,
            format!("Backslash archive member traversal rejected: {name}"),
        ));
    }

    if enforce_content_policy && SECRET_BLOCKING_ENABLED {
        check_path_not_secret(Path::new(&norm)).map_err(|err| map_secret_path_error(&norm, err))?;
    }
    // Reject path-spelling aliases (review nit N1) so two spellings cannot map to
    // the same source walk under different archive names / collision keys.
    // `Path::components()` collapses `//`, a trailing `/`, and a non-leading `.`,
    // so these must be caught on the raw normalized string. Runs AFTER the
    // secret-path check so a credential-shaped URI is still
    // reported as SecretPath rather than masked as an alias.
    if norm == "."
        || norm.starts_with("./")
        || norm.ends_with("/.")
        || norm.contains("/./")
        || norm.contains("//")
        || norm.ends_with('/')
    {
        return Err(member_name_error(
            PackFailureReason::Traversal,
            name,
            format!("Ambiguous archive member path spelling rejected: {name}"),
        ));
    }
    Ok(ValidatedMember {
        #[cfg(unix)]
        name: name.to_string(),
        norm,
        #[cfg(unix)]
        parts,
    })
}

fn member_name_error(
    reason: PackFailureReason,
    name: &str,
    message: impl Into<String>,
) -> PackError {
    PackError::new(reason, Some(name.to_string()), message)
}

fn map_secret_path_error(member: &str, err: crate::upload::UploadError) -> PackError {
    let reason = match err.reason {
        UploadReason::SecretName => PackFailureReason::SecretName,
        UploadReason::SecretPath => PackFailureReason::SecretPath,
        UploadReason::ExcludedDirectory => PackFailureReason::ExcludedDirectory,
        _ => PackFailureReason::Io,
    };
    PackError::with_hits(reason, Some(member.to_string()), err.message, err.hits)
}

// Collision key for member-name dedup (packer `validate_members` + verifier `verify_seen`). This is
// NFKC + Unicode lowercase — an APPROXIMATION of case folding. It catches ASCII case (File.txt vs
// file.txt), NFC/NFKC-equivalent spellings, and compatibility variants (e.g. U+017F LONG S `ſ` folds
// to `s`). It does NOT implement full Unicode Default Case Folding: aliases such as `ß`↔`ss` or Greek
// final-sigma `ς`↔`σ` are NOT folded, so those are not detected as collisions here. (Phase 4 round-2:
// the contract is deliberately narrowed to match the implementation — no case-folding dependency. The
// `CaseFoldCollision`/`UnicodeCollision` reasons name the class DETECTED, not a completeness guarantee.
// The real control against a malicious same-uid forger crafting fold-colliding names is the owner
// disclosure per the verify/module D8 contract, NOT this key.)
fn canonical_member_key(norm: &str) -> String {
    norm.nfkc().flat_map(char::to_lowercase).collect::<String>()
}

fn collision_reason(previous: &str, current: &str) -> PackFailureReason {
    if previous == current {
        return PackFailureReason::DuplicateName;
    }
    let previous_nfc = previous.nfc().collect::<String>();
    let current_nfc = current.nfc().collect::<String>();
    if previous_nfc == current_nfc {
        PackFailureReason::UnicodeCollision
    } else {
        PackFailureReason::CaseFoldCollision
    }
}

fn has_windows_drive_prefix(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic()
}

fn pack_one_member<W: Write + Seek>(
    root: &ArchiveRoot,
    root_path: &Path,
    member: &ValidatedMember,
    zip: &mut ZipWriter<W>,
    options: SimpleFileOptions,
    total_uncompressed: &mut u64,
    content_policy: ArchiveContentPolicy,
) -> Result<ManifestEntry, PackError> {
    let mut file = open_member(root, member)?;
    let pre_metadata = file.metadata().map_err(|err| {
        PackError::new(
            PackFailureReason::Io,
            Some(member.norm.clone()),
            format!("Unable to stat archive member {}: {err}", member.norm),
        )
    })?;
    if !pre_metadata.file_type().is_file() {
        return Err(PackError::new(
            PackFailureReason::NotRegularFile,
            Some(member.norm.clone()),
            format!("Archive member is not a regular file: {}", member.norm),
        ));
    }
    if pre_metadata.len() > max_member_bytes() {
        return Err(PackError::new(
            PackFailureReason::MemberTooLarge,
            Some(member.norm.clone()),
            format!(
                "Archive member is too large ({} bytes > {}): {}",
                pre_metadata.len(),
                max_member_bytes(),
                member.norm
            ),
        ));
    }
    let pre_identity = FileIdentity::from_metadata(&pre_metadata);

    zip.start_file(member.norm.as_str(), options)
        .map_err(zip_write_error(
            Some(member.norm.clone()),
            format!("Unable to add archive member {}", member.norm),
        ))?;

    let cfg = StreamScanConfig {
        scan_content: SECRET_BLOCKING_ENABLED,
        ..StreamScanConfig::default()
    };
    let mut scanner = StreamingSecretScanner::new(cfg);
    let mut buf = vec![0_u8; cfg.chunk];
    let mut member_bytes = 0_u64;
    let mut saw_nul_full_stream = false;
    loop {
        let n = file.read(&mut buf).map_err(|err| {
            PackError::new(
                PackFailureReason::Io,
                Some(member.norm.clone()),
                format!("Unable to read archive member {}: {err}", member.norm),
            )
        })?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        saw_nul_full_stream |= chunk.contains(&0);
        if scanner.update(chunk).is_err()
            && content_policy.enforce_secret_policy()
            && SECRET_BLOCKING_ENABLED
        {
            return Err(PackError::new(
                PackFailureReason::SecretScanOverflow,
                Some(member.norm.clone()),
                format!(
                    "Secret scan overflow rejected in archive member: {}. A credential-shaped run exceeded the bounded streaming scanner limit.",
                    member.norm
                ),
            ));
        }
        member_bytes = member_bytes.saturating_add(n as u64);
        if member_bytes > max_member_bytes() {
            return Err(PackError::new(
                PackFailureReason::MemberTooLarge,
                Some(member.norm.clone()),
                format!(
                    "Archive member is too large ({} bytes > {}): {}",
                    member_bytes,
                    max_member_bytes(),
                    member.norm
                ),
            ));
        }
        *total_uncompressed = total_uncompressed.saturating_add(n as u64);
        if *total_uncompressed > total_uncompressed_source() {
            return Err(PackError::new(
                PackFailureReason::TotalUncompressedExceeded,
                Some(member.norm.clone()),
                format!(
                    "Archive total uncompressed source exceeds limit ({} bytes > {})",
                    *total_uncompressed,
                    total_uncompressed_source()
                ),
            ));
        }
        zip.write_all(chunk).map_err(io_write_error(
            Some(member.norm.clone()),
            format!("Unable to write archive member {}", member.norm),
        ))?;
    }

    let result = scanner.finish();
    test_mutate_member_after_read(root_path, &member.norm);
    let post_metadata = file.metadata().map_err(|err| {
        PackError::new(
            PackFailureReason::Io,
            Some(member.norm.clone()),
            format!("Unable to restat archive member {}: {err}", member.norm),
        )
    })?;
    let post_identity = FileIdentity::from_metadata(&post_metadata);
    if pre_identity != post_identity || result.size != member_bytes {
        return Err(PackError::new(
            PackFailureReason::Toctou,
            Some(member.norm.clone()),
            format!("Archive member changed while being packed: {}", member.norm),
        ));
    }

    match result.outcome {
        StreamOutcome::Hits(hits) => {
            if content_policy.enforce_secret_policy() && SECRET_BLOCKING_ENABLED {
                return Err(PackError::with_hits(
                    PackFailureReason::SecretContent,
                    Some(member.norm.clone()),
                    format!(
                        "Secret-looking content rejected in archive member: {}. Remove credentials/tokens or rerun only with explicitly safe excerpts.",
                        member.norm
                    ),
                    hits,
                ));
            }
        }
        StreamOutcome::Overflow => {
            if content_policy.enforce_secret_policy() && SECRET_BLOCKING_ENABLED {
                return Err(PackError::new(
                    PackFailureReason::SecretScanOverflow,
                    Some(member.norm.clone()),
                    format!(
                        "Secret scan overflow rejected in archive member: {}. A credential-shaped run exceeded the bounded streaming scanner limit.",
                        member.norm
                    ),
                ));
            }
        }
        StreamOutcome::Clean => {}
    }
    if content_policy.enforce_text_policy() && result.non_utf8 {
        return Err(PackError::new(
            PackFailureReason::NonUtf8,
            Some(member.norm.clone()),
            format!("Non-UTF-8 archive member rejected: {}", member.norm),
        ));
    }
    if content_policy.enforce_text_policy() && (result.saw_nul || saw_nul_full_stream) {
        return Err(PackError::new(
            PackFailureReason::Binary,
            Some(member.norm.clone()),
            format!("Binary archive member rejected: {}", member.norm),
        ));
    }

    Ok(ManifestEntry {
        path: member.norm.clone(),
        size: member_bytes,
        sha256: result.sha256_hex,
    })
}

#[cfg(unix)]
fn open_member(root: &ArchiveRoot, member: &ValidatedMember) -> Result<File, PackError> {
    if member.parts.is_empty() {
        return Err(PackError::new(
            PackFailureReason::EmptyName,
            Some(member.norm.clone()),
            format!("Archive member name has no file component: {}", member.name),
        ));
    }

    let mut opened_dirs = Vec::new();
    let mut current_fd = root.as_raw_fd();
    for part in &member.parts[..member.parts.len() - 1] {
        match openat_component(
            current_fd,
            part,
            libc::O_RDONLY
                | libc::O_NOFOLLOW
                | libc::O_DIRECTORY
                | libc::O_NONBLOCK
                | libc::O_CLOEXEC,
        ) {
            Ok(fd) => {
                opened_dirs.push(fd);
                current_fd = fd;
            }
            // Classify BEFORE closing: map_openat_error fstatat's current_fd to
            // tell Symlink from Io, and current_fd is itself one of opened_dirs.
            // Then close every intermediate dir fd so far — a `?` here would leak
            // them and a repeated `a/b/.../missing/f` request could exhaust
            // descriptors (EMFILE DoS) in the daemon.
            Err(err) => {
                let mapped = map_openat_error(current_fd, part, &member.norm, err);
                for fd in opened_dirs.iter().rev() {
                    unsafe {
                        libc::close(*fd);
                    }
                }
                return Err(mapped);
            }
        }
    }

    let final_part = member.parts.last().expect("nonempty member parts");
    let final_fd = openat_component(
        current_fd,
        final_part,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
    )
    .map_err(|err| {
        // Classify before closing (current_fd may be in opened_dirs).
        let mapped = map_openat_error(current_fd, final_part, &member.norm, err);
        for fd in opened_dirs.iter().rev() {
            unsafe {
                libc::close(*fd);
            }
        }
        mapped
    })?;

    for fd in opened_dirs.iter().rev() {
        unsafe {
            libc::close(*fd);
        }
    }

    let file = unsafe { File::from_raw_fd(final_fd) };
    Ok(file)
}

#[cfg(unix)]
fn openat_component(dir_fd: RawFd, part: &CString, flags: i32) -> io::Result<RawFd> {
    let fd = unsafe { libc::openat(dir_fd, part.as_ptr(), flags) };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(fd)
    }
}

#[cfg(unix)]
fn map_openat_error(dir_fd: RawFd, part: &CString, member: &str, err: io::Error) -> PackError {
    // O_NOFOLLOW refuses a symlinked component, but the errno differs by platform
    // and by flags: Linux and the final component (no O_DIRECTORY) yield ELOOP,
    // while macOS yields ENOTDIR for an intermediate symlink opened with
    // O_DIRECTORY. lstat the component itself (no-follow) to classify the
    // rejection precisely. The open already failed closed, so this never follows
    // a link; it only chooses the named-failure reason.
    if err.raw_os_error() == Some(libc::ELOOP) || component_is_symlink(dir_fd, part) {
        PackError::new(
            PackFailureReason::Symlink,
            Some(member.to_string()),
            format!("Symlink archive member rejected: {member}"),
        )
    } else {
        PackError::new(
            PackFailureReason::Io,
            Some(member.to_string()),
            format!("Unable to open archive member {member}: {err}"),
        )
    }
}

#[cfg(unix)]
fn component_is_symlink(dir_fd: RawFd, part: &CString) -> bool {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstatat(dir_fd, part.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
    rc == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFLNK
}

#[cfg(windows)]
fn open_member(root: &ArchiveRoot, member: &ValidatedMember) -> Result<File, PackError> {
    let candidate = root.canonical.join(Path::new(&member.norm));
    let mut cursor = root.canonical.clone();
    let components: Vec<_> = Path::new(&member.norm).components().collect();
    for (index, component) in components.iter().enumerate() {
        let Component::Normal(part) = component else {
            return Err(PackError::new(
                PackFailureReason::Traversal,
                Some(member.norm.clone()),
                format!("Unsafe archive member path: {}", member.norm),
            ));
        };
        cursor.push(part);
        let metadata = fs::symlink_metadata(&cursor).map_err(|err| {
            PackError::new(
                PackFailureReason::Io,
                Some(member.norm.clone()),
                format!("Unable to inspect archive member {}: {err}", member.norm),
            )
        })?;
        if is_windows_reparse_point(&metadata) {
            return Err(PackError::new(
                PackFailureReason::Symlink,
                Some(member.norm.clone()),
                format!(
                    "Windows reparse-point archive member rejected: {}",
                    member.norm
                ),
            ));
        }
        if index + 1 < components.len() && !metadata.is_dir() {
            return Err(PackError::new(
                PackFailureReason::NotRegularFile,
                Some(member.norm.clone()),
                format!("Archive member parent is not a directory: {}", member.norm),
            ));
        }
    }
    let canonical = fs::canonicalize(&candidate).map_err(|err| {
        PackError::new(
            PackFailureReason::Io,
            Some(member.norm.clone()),
            format!(
                "Unable to canonicalize archive member {}: {err}",
                member.norm
            ),
        )
    })?;
    if !canonical.starts_with(&root.canonical) {
        return Err(PackError::new(
            PackFailureReason::Traversal,
            Some(member.norm.clone()),
            format!("Archive member escaped the archive root: {}", member.norm),
        ));
    }
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    let file = options.open(&canonical).map_err(|err| {
        PackError::new(
            PackFailureReason::Io,
            Some(member.norm.clone()),
            format!("Unable to open archive member {}: {err}", member.norm),
        )
    })?;
    let metadata = file.metadata().map_err(|err| {
        PackError::new(
            PackFailureReason::Io,
            Some(member.norm.clone()),
            format!("Unable to stat archive member {}: {err}", member.norm),
        )
    })?;
    if is_windows_reparse_point(&metadata) {
        return Err(PackError::new(
            PackFailureReason::Symlink,
            Some(member.norm.clone()),
            format!(
                "Windows reparse-point archive member rejected: {}",
                member.norm
            ),
        ));
    }
    Ok(file)
}

struct CountingWriter {
    inner: File,
    position: u64,
    len: u64,
    limit: u64,
}

impl CountingWriter {
    fn new(inner: File, limit: u64) -> Self {
        Self {
            inner,
            position: 0,
            len: 0,
            limit,
        }
    }

    fn bytes_written(&self) -> u64 {
        self.len
    }

    fn sync_all(&self) -> io::Result<()> {
        self.inner.sync_all()
    }
}

impl Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let end = self
            .position
            .checked_add(buf.len() as u64)
            .ok_or_else(archive_ceiling_io_error)?;
        if end > self.limit {
            return Err(archive_ceiling_io_error());
        }
        let n = self.inner.write(buf)?;
        self.position = self.position.saturating_add(n as u64);
        self.len = self.len.max(self.position);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl Seek for CountingWriter {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let position = self.inner.seek(pos)?;
        self.position = position;
        Ok(position)
    }
}

fn archive_ceiling_io_error() -> io::Error {
    io::Error::other(ARCHIVE_CEILING_ERROR)
}

fn is_archive_ceiling_error_text(message: &str) -> bool {
    message.contains(ARCHIVE_CEILING_ERROR)
}

fn io_write_error(
    member: Option<String>,
    action: impl Into<String>,
) -> impl FnOnce(io::Error) -> PackError {
    let action = action.into();
    move |err| {
        if is_archive_ceiling_error_text(&err.to_string()) {
            PackError::new(
                PackFailureReason::ArchiveCeilingExceeded,
                member,
                format!(
                    "Generated archive exceeds limit ({} bytes): {action}",
                    generated_archive_ceiling()
                ),
            )
        } else {
            PackError::new(PackFailureReason::Io, member, format!("{action}: {err}"))
        }
    }
}

fn zip_write_error(
    member: Option<String>,
    action: impl Into<String>,
) -> impl FnOnce(ZipError) -> PackError {
    let action = action.into();
    move |err| {
        if is_archive_ceiling_error_text(&err.to_string()) {
            PackError::new(
                PackFailureReason::ArchiveCeilingExceeded,
                member,
                format!(
                    "Generated archive exceeds limit ({} bytes): {action}",
                    generated_archive_ceiling()
                ),
            )
        } else {
            PackError::new(PackFailureReason::Io, member, format!("{action}: {err}"))
        }
    }
}

#[derive(Debug, Clone)]
struct VerifiedArchive {
    sha256: String,
    bytes: u64,
    total_uncompressed: u64,
    manifest: Vec<ManifestEntry>,
}

fn open_read_nofollow(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    #[cfg(windows)]
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    let file = options.open(path)?;
    #[cfg(windows)]
    if is_windows_reparse_point(&file.metadata()?) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Windows reparse point rejected",
        ));
    }
    Ok(file)
}

fn verify_archive(
    path: &Path,
    expected_bytes: u64,
    expected_identity: FileIdentity,
    expected_manifest: &[ManifestEntry],
) -> Result<VerifiedArchive, PackError> {
    let mut file = open_read_nofollow(path).map_err(|err| {
        PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            format!(
                "Unable to reopen archive for verification {}: {err}",
                path.display()
            ),
        )
    })?;
    let metadata = file.metadata().map_err(|err| {
        PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            format!(
                "Unable to stat archive for verification {}: {err}",
                path.display()
            ),
        )
    })?;
    // The reopened file must be the exact one we just wrote (same inode/dev and,
    // critically, the same unforgeable ctime). A substituted archive — even a
    // byte-length-matched, internally self-consistent one — is rejected here.
    if FileIdentity::from_metadata(&metadata) != expected_identity {
        return Err(PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            "Archive output was replaced before verification",
        ));
    }
    if metadata.len() != expected_bytes {
        return Err(PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            format!(
                "Archive size changed before verification ({} != {expected_bytes})",
                metadata.len()
            ),
        ));
    }

    let mut digest = Sha256::new();
    let mut buf = [0_u8; 1024 * 1024];
    let mut bytes = 0_u64;
    loop {
        let n = file.read(&mut buf).map_err(|err| {
            PackError::new(
                PackFailureReason::VerifyFailed,
                None,
                format!(
                    "Unable to read archive for verification {}: {err}",
                    path.display()
                ),
            )
        })?;
        if n == 0 {
            break;
        }
        bytes = bytes.saturating_add(n as u64);
        digest.update(&buf[..n]);
    }
    if bytes != expected_bytes {
        return Err(PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            format!(
                "Archive read length changed before verification ({bytes} != {expected_bytes})"
            ),
        ));
    }
    let sha256 = format!("{:x}", digest.finalize());

    file.seek(SeekFrom::Start(0)).map_err(|err| {
        PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            format!(
                "Unable to seek archive for verification {}: {err}",
                path.display()
            ),
        )
    })?;
    let mut archive = ZipArchive::new(file).map_err(|err| {
        PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            format!("Unable to parse archive central directory: {err}"),
        )
    })?;

    let manifest = read_manifest_from_archive(&mut archive, true)?;
    // Trust flows from the scan: the archive's own manifest must match the one
    // we built from the scanned source bytes, not merely be self-consistent.
    if manifest.as_slice() != expected_manifest {
        return Err(PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            "Archive manifest does not match scanned source manifest",
        ));
    }
    if manifest.iter().any(|entry| entry.path == MANIFEST_NAME) {
        return Err(PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            "Archive manifest must not include itself",
        ));
    }

    let mut expected: HashSet<String> = manifest.iter().map(|entry| entry.path.clone()).collect();
    if expected.len() != manifest.len() {
        return Err(PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            "Archive manifest contains duplicate paths",
        ));
    }
    expected.insert(MANIFEST_NAME.to_string());

    let mut actual = HashSet::new();
    for idx in 0..archive.len() {
        let entry = archive.by_index(idx).map_err(|err| {
            PackError::new(
                PackFailureReason::VerifyFailed,
                None,
                format!("Unable to inspect archive member {idx}: {err}"),
            )
        })?;
        actual.insert(entry.name().to_string());
    }
    if actual.len() != archive.len() || actual != expected {
        return Err(PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            "Archive member set does not match manifest",
        ));
    }

    let manifest_by_path: HashMap<String, ManifestEntry> = manifest
        .iter()
        .cloned()
        .map(|entry| (entry.path.clone(), entry))
        .collect();
    let mut total_uncompressed = 0_u64;
    for idx in 0..archive.len() {
        let mut entry = archive.by_index(idx).map_err(|err| {
            PackError::new(
                PackFailureReason::VerifyFailed,
                None,
                format!("Unable to open archive member {idx}: {err}"),
            )
        })?;
        let name = entry.name().to_string();
        if name == MANIFEST_NAME {
            continue;
        }
        if entry.size() > max_member_bytes() {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                Some(name),
                "Archive member exceeds per-member verification limit",
            ));
        }
        total_uncompressed = total_uncompressed.saturating_add(entry.size());
        if total_uncompressed > total_uncompressed_source() {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                Some(name),
                "Archive exceeds total uncompressed verification limit",
            ));
        }
        let expected_entry = manifest_by_path.get(&name).ok_or_else(|| {
            PackError::new(
                PackFailureReason::VerifyFailed,
                Some(name.clone()),
                "Archive member missing from manifest",
            )
        })?;
        let mut member_digest = Sha256::new();
        let mut member_bytes = 0_u64;
        loop {
            let n = entry.read(&mut buf).map_err(|err| {
                PackError::new(
                    PackFailureReason::VerifyFailed,
                    Some(name.clone()),
                    format!("Unable to verify archive member {name}: {err}"),
                )
            })?;
            if n == 0 {
                break;
            }
            member_bytes = member_bytes.saturating_add(n as u64);
            if member_bytes > max_member_bytes() || member_bytes > expected_entry.size {
                return Err(PackError::new(
                    PackFailureReason::VerifyFailed,
                    Some(name.clone()),
                    "Archive member exceeded verification read limit",
                ));
            }
            member_digest.update(&buf[..n]);
        }
        let sha = format!("{:x}", member_digest.finalize());
        if entry.size() != expected_entry.size
            || member_bytes != expected_entry.size
            || sha != expected_entry.sha256
        {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                Some(name),
                "Archive member content does not match manifest",
            ));
        }
    }

    Ok(VerifiedArchive {
        sha256,
        bytes,
        total_uncompressed,
        manifest,
    })
}

/// Result of independently verifying an already-built archive at the upload boundary.
#[derive(Debug)]
pub struct VerifiedUpload {
    pub member_count: usize,
    pub total_uncompressed: u64,
    pub archive_sha256: String,
}

/// Stand-alone verification of an EXISTING archive at the daemon UPLOAD boundary.
///
/// `verify_archive` (above) trusts a just-built, in-memory scanned manifest — it only
/// re-hashes. This function instead re-derives trust from scratch for an archive built
/// elsewhere (the executor's overview bundle): it INDEPENDENTLY re-scans every member's
/// content with the same streaming secret scanner the packer uses, enforces member-name
/// safety, rejects directory/symlink/non-regular entries, applies all size/count and
/// zip-bomb ceilings, and cross-checks the embedded manifest for structural consistency
/// (member set + per-member size/sha256). It does NOT trust the embedded manifest's
/// trigger the upload, not cryptographic provenance.
///
/// Every plaintext CARRIER is covered: member bodies are streaming-scanned (Phase 4 fix E area), the
/// manifest bytes are scanned and its schema is strict with no unknown/ignored fields (round-3 B1), the
/// ZIP metadata the gate never writes — archive + per-entry central-directory comments and extra
/// fields — is rejected outright (round-3), AND a RAW ZIP LAYOUT INVARIANT (round-4) byte-parses the
/// local file headers and EOCD directly to reject the zip-crate-blind carriers: prepended/SFX bytes
/// (offset != 0), a divergent local-header filename, a non-empty local-header extra field, ZIP data
/// descriptors, and inter-record slack — every byte of a gate-built archive is accounted for. So a
/// hand-forged zip cannot smuggle scanner-detectable plaintext secret shapes past `scan-upload`'s
/// blanket archive rejection (encoded / split / obfuscated / novel content inside a legitimately
/// scanned member body, or generic cookie/session values, can still pass — see the scanner's
/// best-effort D8 contract). Same patterns/ceilings as the packer (no caller bypass flags).
///
/// D8 honesty (contract, Phase 4 bug B): this is "accept-clean-after-re-validation", NOT a proof
/// of gate provenance. There is no MAC/signature binding the archive to the gate, so a same-uid
/// party CAN hand-build a structurally-valid, SCANNER-CLEAN archive that this function accepts — it
/// is then indistinguishable from a gate-built one, BY DESIGN. The guarantee is "the accepted
/// archive is structurally safe and scanner-clean (no detected secret-looking plaintext)", not
/// "the gate authored it" and not "free of all secrets". The real control
/// against a malicious same-uid party is the owner reviewing the disclosure and consciously
/// triggering the upload, not cryptographic provenance.
pub fn verify_archive_upload(path: &Path) -> Result<VerifiedUpload, PackError> {
    verify_archive_upload_with_content_policy(path, true)
}

/// Structural archive verification used only for owner-whitelisted browser profiles. It retains
/// every path/type/layout/size/hash/zip-bomb invariant while optionally disabling secret and
/// text/binary content policy. The manifest remains strict and every member is still fully read and
/// hashed, so this is not an archive-integrity bypass.
pub fn verify_archive_upload_with_content_policy(
    path: &Path,
    enforce_content_policy: bool,
) -> Result<VerifiedUpload, PackError> {
    let mut file = open_read_nofollow(path).map_err(|err| {
        PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            format!(
                "Unable to open archive for upload verification {}: {err}",
                path.display()
            ),
        )
    })?;
    let metadata = file.metadata().map_err(|err| {
        PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            format!("Unable to stat archive {}: {err}", path.display()),
        )
    })?;
    if !metadata.file_type().is_file() {
        return Err(PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            format!("Archive upload is not a regular file: {}", path.display()),
        ));
    }
    if metadata.len() > generated_archive_ceiling() {
        return Err(PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            format!(
                "Archive file exceeds the upload ceiling ({} > {})",
                metadata.len(),
                generated_archive_ceiling()
            ),
        ));
    }

    let mut digest = Sha256::new();
    let mut whole = [0_u8; 1024 * 1024];
    loop {
        let n = file.read(&mut whole).map_err(|err| {
            PackError::new(
                PackFailureReason::VerifyFailed,
                None,
                format!("Unable to read archive {}: {err}", path.display()),
            )
        })?;
        if n == 0 {
            break;
        }
        digest.update(&whole[..n]);
    }
    let archive_sha256 = format!("{:x}", digest.finalize());
    // Phase 4 round-5 fix #5 (TOCTOU): the raw layout check reads raw bytes from a SECOND descriptor
    // so the main `file` can be owned by ZipArchive. Re-opening by PATH could race and validate a
    // different file than ZipArchive holds — so CLONE the already-opened, type/ceiling-checked file
    // descriptor (same inode/device) and pass that clone into the layout check instead of the path.
    let file_len = metadata.len();
    let raw_descriptor = file.try_clone().map_err(|err| {
        PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            format!("Unable to duplicate archive descriptor for layout check: {err}"),
        )
    })?;
    file.seek(SeekFrom::Start(0)).map_err(|err| {
        PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            format!("Unable to seek archive {}: {err}", path.display()),
        )
    })?;
    let mut archive = ZipArchive::new(file).map_err(|err| {
        PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            format!("Unable to parse archive central directory: {err}"),
        )
    })?;
    // Phase 4 round-5 (convergent — EVERY byte accounted for): enforce a RAW ZIP LAYOUT INVARIANT
    // matching what the gate packer emits, byte-by-byte. Earlier rounds closed central-directory
    // carriers and the basic local-header surname/extra/flags; round-5 closes the leftover bytes the
    // zip crate ignores: the full local fixed-header, the terminal slack before the central directory,
    // ZIP64 structures, and the compressed-data tail (full deflate consumption). See `verify_raw_zip_layout`.
    // Phase 4 round-8: enforce the member-count ceiling BEFORE the raw-layout walk — without this, a
    // forged archive of many members could force large layout-walk work before the later count check.
    if archive.len() > MAX_MEMBER_COUNT + 1 {
        return Err(PackError::new(
            PackFailureReason::MemberCountExceeded,
            None,
            format!(
                "Archive member count exceeds limit ({} > {})",
                archive.len(),
                MAX_MEMBER_COUNT
            ),
        ));
    }
    verify_raw_zip_layout(raw_descriptor, file_len, &mut archive)?;
    // Phase 4 round-3: reject ZIP metadata carriers the gate packer never writes. A non-empty
    // archive-level comment can carry plaintext outside every scanned member body; gate archives have
    // none, so any present marks a non-gate forgery. (Per-entry comments + extra fields are rejected in
    // the member loop below; the manifest bytes are scanned in read_manifest_from_archive.)
    if !archive.comment().is_empty() {
        return Err(PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            "Archive carries a non-empty ZIP comment (gate archives have none)",
        ));
    }

    let manifest = read_manifest_from_archive(&mut archive, enforce_content_policy)?;
    if manifest.iter().any(|entry| entry.path == MANIFEST_NAME) {
        return Err(PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            "Archive manifest must not include itself",
        ));
    }
    let mut expected: HashSet<String> = manifest.iter().map(|entry| entry.path.clone()).collect();
    if expected.len() != manifest.len() {
        return Err(PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            "Archive manifest contains duplicate paths",
        ));
    }
    expected.insert(MANIFEST_NAME.to_string());
    let mut actual = HashSet::new();
    for idx in 0..archive.len() {
        let entry = archive.by_index(idx).map_err(|err| {
            PackError::new(
                PackFailureReason::VerifyFailed,
                None,
                format!("Unable to inspect archive member {idx}: {err}"),
            )
        })?;
        actual.insert(entry.name().to_string());
    }
    if actual.len() != archive.len() || actual != expected {
        return Err(PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            "Archive member set does not match manifest",
        ));
    }

    let manifest_by_path: HashMap<String, ManifestEntry> = manifest
        .iter()
        .cloned()
        .map(|entry| (entry.path.clone(), entry))
        .collect();
    let cfg = StreamScanConfig {
        scan_content: enforce_content_policy && SECRET_BLOCKING_ENABLED,
        ..StreamScanConfig::default()
    };
    let mut total_uncompressed = 0_u64;
    let mut member_count = 0_usize;
    // Phase 4 fix C: cross-member canonical collision set for the verifier, seeded with the manifest
    // key so a member colliding with another member OR the manifest (case-fold/Unicode) is rejected.
    let mut verify_seen: HashMap<String, String> = HashMap::new();
    verify_seen.insert(
        canonical_member_key(MANIFEST_NAME),
        MANIFEST_NAME.to_string(),
    );
    for idx in 0..archive.len() {
        let mut entry = archive.by_index(idx).map_err(|err| {
            PackError::new(
                PackFailureReason::VerifyFailed,
                None,
                format!("Unable to open archive member {idx}: {err}"),
            )
        })?;
        let name = entry.name().to_string();
        let is_manifest = name == MANIFEST_NAME;
        // Phase 4 round-3: reject per-entry ZIP metadata carriers (comment / extra field) for EVERY
        // entry including the manifest. The gate packer writes neither, so any present marks a non-gate
        // forgery that could carry plaintext outside the scanned member body.
        if !entry.comment().is_empty() {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                Some(name.clone()),
                "Archive member carries a non-empty ZIP comment (gate archives have none)",
            ));
        }
        if entry.extra_data().is_some_and(|extra| !extra.is_empty()) {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                Some(name.clone()),
                "Archive member carries ZIP extra-field data (gate archives have none)",
            ));
        }
        // Reject anything the packer would never write: directories, symlinks, or ANY other
        // non-regular entry (FIFO / char / block device / socket) — they resolve out-of-tree or to a
        // device on extraction. (Phase 4 fix D/E) These type checks apply to EVERY entry INCLUDING
        // the gate manifest, so a symlink-mode manifest entry cannot slip through the `continue` below.
        if entry.is_dir() {
            return Err(PackError::new(
                PackFailureReason::NotRegularFile,
                Some(name),
                "Archive directory entry rejected",
            ));
        }
        if let Some(mode) = entry.unix_mode() {
            let type_bits = mode & 0o170000;
            // type_bits == 0 → the zip carries no Unix type bits (ambiguous; content scan + manifest
            // hash still gate it). Any PRESENT type that is not a regular file is rejected.
            if type_bits != 0 && type_bits != 0o100000 {
                return Err(PackError::new(
                    PackFailureReason::NotRegularFile,
                    Some(name),
                    "Archive non-regular-file entry rejected (only regular files are allowed)",
                ));
            }
        }
        if is_manifest {
            // The manifest's content/shape is validated separately via read_manifest_from_archive;
            // its TYPE is now checked above. Do not scan it as a user member.
            continue;
        }
        // Re-validate the member name (charset/traversal/collision-shape) defensively, and run the
        // SAME cross-member canonical collision check the packer's validate_members does (Phase 4 fix
        // C) — verifying each name independently let case-fold/Unicode-colliding members both pass.
        let validated = validate_member_name(&name, enforce_content_policy)?;
        let collision_key = canonical_member_key(&validated.norm);
        if let Some(previous) = verify_seen.get(&collision_key) {
            return Err(PackError::new(
                collision_reason(previous, &validated.norm),
                Some(validated.norm.clone()),
                format!(
                    "Archive member collides (case-fold/Unicode) with another member or the manifest: {} conflicts with {}",
                    validated.norm, previous
                ),
            ));
        }
        verify_seen.insert(collision_key, validated.norm.clone());
        let expected_entry = manifest_by_path.get(&name).ok_or_else(|| {
            PackError::new(
                PackFailureReason::VerifyFailed,
                Some(name.clone()),
                "Archive member missing from manifest",
            )
        })?;
        if entry.size() != expected_entry.size || entry.size() > max_member_bytes() {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                Some(name),
                "Archive member size does not match manifest or exceeds limit",
            ));
        }

        let mut scanner = StreamingSecretScanner::new(cfg);
        let mut buf = vec![0_u8; cfg.chunk];
        let mut member_bytes = 0_u64;
        let mut saw_nul = false;
        loop {
            let n = entry.read(&mut buf).map_err(|err| {
                PackError::new(
                    PackFailureReason::VerifyFailed,
                    Some(name.clone()),
                    format!("Unable to read archive member {name}: {err}"),
                )
            })?;
            if n == 0 {
                break;
            }
            let chunk = &buf[..n];
            saw_nul |= chunk.contains(&0);
            if scanner.update(chunk).is_err() && enforce_content_policy && SECRET_BLOCKING_ENABLED {
                return Err(PackError::new(
                    PackFailureReason::SecretScanOverflow,
                    Some(name.clone()),
                    format!(
                        "Secret scan overflow rejected in archive member: {name}. A credential-shaped run exceeded the bounded streaming scanner limit."
                    ),
                ));
            }
            member_bytes = member_bytes.saturating_add(n as u64);
            if member_bytes > max_member_bytes() || member_bytes > expected_entry.size {
                return Err(PackError::new(
                    PackFailureReason::MemberTooLarge,
                    Some(name.clone()),
                    "Archive member exceeded verification read limit",
                ));
            }
            total_uncompressed = total_uncompressed.saturating_add(n as u64);
            if total_uncompressed > total_uncompressed_source() {
                return Err(PackError::new(
                    PackFailureReason::TotalUncompressedExceeded,
                    Some(name.clone()),
                    "Archive exceeds total uncompressed verification limit",
                ));
            }
        }
        let result = scanner.finish();
        match result.outcome {
            StreamOutcome::Hits(hits) => {
                if enforce_content_policy && SECRET_BLOCKING_ENABLED {
                    return Err(PackError::with_hits(
                        PackFailureReason::SecretContent,
                        Some(name.clone()),
                        format!(
                            "Secret-looking content rejected in archive member: {name}. Remove credentials/tokens or rerun only with explicitly safe excerpts."
                        ),
                        hits,
                    ));
                }
            }
            StreamOutcome::Overflow => {
                if enforce_content_policy && SECRET_BLOCKING_ENABLED {
                    return Err(PackError::new(
                        PackFailureReason::SecretScanOverflow,
                        Some(name.clone()),
                        format!("Secret scan overflow rejected in archive member: {name}."),
                    ));
                }
            }
            StreamOutcome::Clean => {}
        }
        if enforce_content_policy && result.non_utf8 {
            return Err(PackError::new(
                PackFailureReason::NonUtf8,
                Some(name.clone()),
                format!("Non-UTF-8 archive member rejected: {name}"),
            ));
        }
        if enforce_content_policy && (result.saw_nul || saw_nul) {
            return Err(PackError::new(
                PackFailureReason::Binary,
                Some(name.clone()),
                format!("Binary archive member rejected: {name}"),
            ));
        }
        if member_bytes != expected_entry.size || result.sha256_hex != expected_entry.sha256 {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                Some(name),
                "Archive member content does not match manifest",
            ));
        }
        member_count += 1;
    }

    Ok(VerifiedUpload {
        member_count,
        total_uncompressed,
        archive_sha256,
    })
}

// Phase 4 round-4: enforce a RAW ZIP LAYOUT INVARIANT by byte-parsing local file headers and the
// EOCD directly, rather than trusting the central-directory view the zip crate exposes. A gate-packed
// archive has a fully deterministic layout (offset 0, flags 0 / no data descriptor, local filename
// bytes equal the central filename bytes, local extra length 0, contiguous records, empty EOCD
// comment), so any deviation marks a non-gate forgery that could carry scanner-detectable plaintext in
// unmodeled archive bytes. This closes the full carrier class (SFX/preamble, local-header
// filename/extra, inter-record slack) WITHOUT rejecting the gate's own output.
//
// We read raw bytes from a SECOND descriptor on the same path (the main `file` is owned by
// ZipArchive), and use each `ZipFile`'s `header_start`/`data_start` accessors to locate the matching
// local header for byte comparison. This is path-restricted to the already-type/space-checked upload
// file (`verify_archive_upload` guards non-regular + ceiling before this runs).
fn verify_raw_zip_layout(
    mut raw: File,
    file_len: u64,
    archive: &mut ZipArchive<File>,
) -> Result<(), PackError> {
    // (a) No prepended SFX/preamble bytes: the archive begins at file offset 0.
    if archive.offset() != 0 {
        return Err(PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            "Archive has prepended bytes before the ZIP (gate archives start at offset 0)",
        ));
    }
    // (b) EOCD comment + ZIP64 carriers. `archive.comment()` is the EOCD comment (a plaintext carrier
    // the gate never writes). `archive.zip64_comment()` returns the ZIP64 EOCD *extensible-data-sector*
    // ONLY when a ZIP64 EOCD structure is present — a gate archive (well under the <4GiB ceilings, no
    // ZIP64) has None. Any presence marks a non-gate forgery carrying unmodeled bytes; reject it.
    if !archive.comment().is_empty() {
        return Err(PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            "Archive carries a non-empty EOCD comment (gate archives have none)",
        ));
    }
    if archive.zip64_comment().is_some() {
        return Err(PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            "Archive carries a ZIP64 EOCD extensible-data sector (gate archives are non-ZIP64)",
        ));
    }

    // Local file header layout (PKWARE APPNOTE 4.3.7): signature 0x04034b50 (4), version needed (2),
    // general-purpose bit flag (2), compression method (2), mod time (2), mod date (2), CRC-32 (4),
    // compressed size (4), uncompressed size (4), file name length (2), extra field length (2) = 30
    // bytes fixed prefix, then name then extra; data follows at data_start as reported by the reader.
    const LFH_SIG: u32 = 0x04034b50;
    const LFH_FIXED: usize = 30;
    // Gate-canonical local-header flags. The gate writer emits flags == 0 (no data descriptor, no
    // language, no strong-encryption, nothing). Bit 3 (data descriptor) is the post-compression size
    // carrier; the full flags==0 makes every fixed field a gate value.
    const GATE_LFH_FLAGS: u16 = 0;
    // Gate-canonical version-made-by (central header bytes 4..5) = host_system << 8 | version_needed.
    // The gate writer emits host system 3 (Unix) with the method-dependent version-needed (20 Deflated
    // / 10 Stored), so the low byte mirrors version_needed and the high byte is the Unix host (3).
    const GATE_HOST_UNIX: u8 = 3;
    // Gate-canonical DOS last-modified timestamp the packer pins into every member (1980-01-01
    // 00:00:00 = zip::DateTime::default(), datepart 0x0021 / timepart 0).
    const GATE_DOS_TIME: u16 = 0;
    const GATE_DOS_DATE: u16 = 0x0021;
    fn expected_version_needed(method: CompressionMethod) -> u16 {
        match method {
            CompressionMethod::Deflated => 20_u16,
            CompressionMethod::Stored => 10_u16,
            _ => 0,
        }
    }
    fn expected_version_made_by(method: CompressionMethod) -> u16 {
        ((GATE_HOST_UNIX as u16) << 8) | expected_version_needed(method)
    }
    // EOCD signature + minimum EOCD size (22 bytes, no comment). The classic EOCD record is the only
    // control structure following the central directory in a gate archive.
    const EOCD_SIG: u32 = 0x06054b50;
    const EOCD_MIN_SIZE: usize = 22;

    // Track the byte position where each local header is expected (records must be contiguous, no
    // inter-record slack). For the gate layout, member N's local header begins where member N-1's
    // compressed data ended.
    let mut next_expected: u64 = 0;

    // Phase 4 round-8 fix D-section (deflate DoS): determine each member's ACTUAL raw data end
    // independently of the declared comp_size — the trusted boundary is the next member's header_start
    // (or archive.central_directory_start() for the last). Pre-collect the minimal layout so the loop
    // can assert data_start.checked_add(comp_size) == Some(real_data_end) BEFORE any inflate/read work
    // (a forged oversized comp_size is rejected without allocation/decode). Also seed an aggregate
    // uncompressed byte tracker bounded by total_uncompressed_source().
    let cd_start_boundary = archive.central_directory_start();
    let total_aggregate_cap = total_uncompressed_source();
    // Collect (name, header_start, data_start, comp_size, uncomp_size). We re-derive method/name per
    // member inside the loop (the zip reader is the source of truth for those bytes).
    let mut layout: Vec<(u64, u64, u64, u64)> = Vec::with_capacity(archive.len());
    let mut manifest_count: usize = 0;
    for idx in 0..archive.len() {
        let entry = archive.by_index(idx).map_err(|err| {
            PackError::new(
                PackFailureReason::VerifyFailed,
                None,
                format!("Unable to pre-inspect archive member {idx}: {err}"),
            )
        })?;
        // Phase 4 round-10: prove EXACT manifest uniqueness BEFORE the raw-walk decode loop. The
        // aggregate-uncompressed ceiling excludes the manifest entry (it is gate-internal metadata,
        // not source). Without this precheck, a forged archive of many duplicate
        // .webai-archive-manifest.json Deflated entries would have every one aggregate-skipped, and
        // the per-member deflate-consumption helper (which only enforces the per-member ceiling) could
        // force repeated inflate work past the aggregate cap before the later duplicate-member-set
        // rejection. Requiring exactly one manifest up front — before any payload decode — closes that
        // ordering/DoS hole. (A non-manifest duplicate-name archive is handled by the later manifest
        // cross-check; only the manifest-exclude path needs this precondition because it is the
        // aggregate ceiling's escape hatch.)
        if entry.name() == MANIFEST_NAME {
            manifest_count += 1;
        }
        layout.push((
            entry.header_start(),
            entry.data_start(),
            entry.compressed_size(),
            entry.size(),
        ));
    }
    if manifest_count != 1 {
        return Err(PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            format!(
                "Archive must contain exactly one gate manifest entry (found {manifest_count})"
            ),
        ));
    }
    let mut aggregate_uncomp: u64 = 0;

    for idx in 0..archive.len() {
        let entry = archive.by_index(idx).map_err(|err| {
            PackError::new(
                PackFailureReason::VerifyFailed,
                None,
                format!("Unable to inspect archive member {idx} for layout check: {err}"),
            )
        })?;
        let central_name = entry.name().as_bytes();
        let (header_start, data_start, comp_size, uncomp_size) = layout[idx];
        let method = entry.compression();
        // Contiguity: this local header must begin exactly where the prior record ended.
        if header_start != next_expected {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                Some(entry.name().to_string()),
                "Archive local headers are not contiguous (gate archives have no inter-record slack)",
            ));
        }

        // Read the 30-byte fixed prefix of the local file header at header_start.
        raw.seek(SeekFrom::Start(header_start)).map_err(|err| {
            PackError::new(
                PackFailureReason::VerifyFailed,
                Some(entry.name().to_string()),
                format!("Unable to seek local file header: {err}"),
            )
        })?;
        let mut fixed = [0_u8; LFH_FIXED];
        raw.read_exact(&mut fixed).map_err(|err| {
            PackError::new(
                PackFailureReason::VerifyFailed,
                Some(entry.name().to_string()),
                format!("Unable to read local file header: {err}"),
            )
        })?;
        // Phase 4 round-6: validate the ENTIRE local fixed header byte-for-byte against central +
        // gate-canonical values (round-5 left bytes 4..5 version-needed and 10..13 DOS time/date
        // unvalidated — a 6-byte plaintext carrier the zip crate ignores). Every fixed field is now
        // either gate-canonical or matched to the central-directory value.
        let l_sig = u32::from_le_bytes([fixed[0], fixed[1], fixed[2], fixed[3]]);
        if l_sig != LFH_SIG {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                Some(entry.name().to_string()),
                "Archive local file header signature mismatch",
            ));
        }
        // Version-needed-to-extract (bytes 4..5): gate-canonical and method-dependent (20 Deflated /
        // 10 Stored — the gate's SimpleFileOptions emits the method's minimum version).
        let l_version_needed = u16::from_le_bytes([fixed[4], fixed[5]]);
        if l_version_needed != expected_version_needed(method) {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                Some(entry.name().to_string()),
                "Archive member local-header version-needed is not the gate-canonical value for its method",
            ));
        }
        let l_flags = u16::from_le_bytes([fixed[6], fixed[7]]);
        if l_flags != GATE_LFH_FLAGS {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                Some(entry.name().to_string()),
                "Archive member local-header flags are not the gate-canonical 0 (no data descriptor)",
            ));
        }
        // Local compression method must equal the central-directory method the gate writer chose
        // (Deflated for source members, Stored for the manifest) AND be one of the gate-canonical u16
        // values (DEFLATE=8, STORE=0). A divergent local method is an ignored-field carrier and would
        // also mislead the deflate-consumption check below.
        let l_method = u16::from_le_bytes([fixed[8], fixed[9]]);
        let allowed_u16 = match method {
            CompressionMethod::Deflated => Some(8_u16),
            CompressionMethod::Stored => Some(0_u16),
            // The gate writer only ever emits Deflated/Stored; anything else is rejected at the
            // method branch below so we never compare an unknown method's u16 here.
            _ => None,
        };
        if allowed_u16 != Some(l_method) {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                Some(entry.name().to_string()),
                "Archive member local-header compression method differs from the central directory or is not gate-canonical",
            ));
        }
        // DOS last-modified time/date (local bytes 10..13): the gate writer pins a FIXED
        // gate-canonical timestamp (1980-01-01 00:00:00 → datepart 0x0021, timepart 0) into every
        // member; a forger patching local+central to a matching-but-different valid DOS datetime would
        // otherwise carry an unmodeled metadata field. Assert the exact gate value.
        let l_mod_time = u16::from_le_bytes([fixed[10], fixed[11]]);
        let l_mod_date = u16::from_le_bytes([fixed[12], fixed[13]]);
        if (l_mod_time, l_mod_date) != (GATE_DOS_TIME, GATE_DOS_DATE) {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                Some(entry.name().to_string()),
                "Archive member local-header DOS time/date is not the gate-canonical fixed timestamp",
            ));
        }
        // Local CRC + compressed/uncompressed sizes must equal the central-directory values. The zip
        // crate trusts the central directory for these; the local copies are an ignored carrier that
        // must match exactly (byte-for-byte via the comparable integers).
        let l_crc = u32::from_le_bytes([fixed[14], fixed[15], fixed[16], fixed[17]]);
        let l_comp = u32::from_le_bytes([fixed[18], fixed[19], fixed[20], fixed[21]]) as u64;
        let l_uncomp = u32::from_le_bytes([fixed[22], fixed[23], fixed[24], fixed[25]]) as u64;
        let entry_crc = entry.crc32();
        if l_crc != entry_crc || l_comp != comp_size || l_uncomp != uncomp_size {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                Some(entry.name().to_string()),
                "Archive member local-header CRC/size fields differ from the central directory",
            ));
        }
        let name_len = u16::from_le_bytes([fixed[26], fixed[27]]) as usize;
        let extra_len = u16::from_le_bytes([fixed[28], fixed[29]]) as usize;

        // Local extra length must be 0 (gate's writer emits none in the local header).
        if extra_len != 0 {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                Some(entry.name().to_string()),
                "Archive member has a non-empty local-file-header extra field (gate archives have none)",
            ));
        }

        // Local filename bytes must EXACTLY equal the central-directory filename bytes. The zip crate
        // resolves identity from the central directory and ignores a divergent local name, so a forger
        // could stash plaintext there; a byte-equal check closes it.
        let mut local_name = vec![0_u8; name_len];
        raw.read_exact(&mut local_name).map_err(|err| {
            PackError::new(
                PackFailureReason::VerifyFailed,
                Some(entry.name().to_string()),
                format!("Unable to read local file name: {err}"),
            )
        })?;
        if local_name != central_name {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                Some(entry.name().to_string()),
                "Archive local-header filename differs from the central-directory filename",
            ));
        }

        // The reader-reported data_start must equal header_start + fixed prefix + name + extra (no
        // unmodeled bytes between the headers and the compressed data).
        let computed_data_start =
            header_start + LFH_FIXED as u64 + name_len as u64 + extra_len as u64;
        if data_start != computed_data_start {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                Some(entry.name().to_string()),
                "Archive compressed data does not begin where the local header ends",
            ));
        }

        // Phase 4 round-5 fix #4 (compressed-data tail): the decompressed body is scanned separately,
        // but the COMPRESSED bytes are only accounted-for if the deflate stream actually consumed all
        // comp_size bytes. Many deflate stacks accept a valid stream followed by trailing plaintext
        // inside the declared compressed-size range (clean decompression, hash-match, yet a tail carrier).
        // For Deflate, decompress the declared range and require the decompressor's total_in == comp_size.
        // For Stored, require comp_size == uncomp_size (the bytes ARE the body, already scanned) and that
        // the method is Stored. Methods the gate never emits are rejected (the writer uses Deflated +
        // Stored only).
        // Phase 4 round-8 fix (closing the vacuous-span DoS gap contractually pointed out by the
        // reviewer): the trusted upper bound for a member's COMPRESSED bytes is NOT the declared
        // comp_size, but the next record boundary — the next member's header_start, or
        // archive.central_directory_start() for the LAST member. (Both are already validated by the
        // contiguity/terminal-boundary assertions.) Require data_start.checked_add(comp_size) ==
        // Some(real_data_end) BEFORE any decode, so a forged oversized comp_size is rejected without
        // allocate/inflate work. This is also the bound the deflate helper must read within.
        let real_data_end = if idx + 1 < layout.len() {
            layout[idx + 1].0 // next member's header_start
        } else {
            cd_start_boundary
        };
        match data_start.checked_add(comp_size) {
            Some(end) if end == real_data_end => {}
            _ => {
                return Err(PackError::new(
                    PackFailureReason::VerifyFailed,
                    Some(entry.name().to_string()),
                    "Archive member's declared compressed size does not end exactly at the next record boundary",
                ));
            }
        }
        // Aggregate uncompressed running-total ceiling, enforced BEFORE decode (a zip-bomb of many
        // individually-bounded deflate members cannot force large aggregate inflate work past the gate
        // total cap before rejection). The gate manifest is NOT counted — the packer's
        // total_uncompressed and the later semantic pass both count SOURCE members only (the manifest is
        // gate-internal metadata written after the source stream); counting it here would reject a valid
        // gate-built archive at exactly the source-total cap. The manifest is single (duplicate-manifest
        // rejection is enforced in the manifest set check) so excluding it does not reopen a zip-bomb.
        let entry_is_manifest = central_name == MANIFEST_NAME.as_bytes();
        if !entry_is_manifest {
            aggregate_uncomp = aggregate_uncomp.saturating_add(uncomp_size);
            if aggregate_uncomp > total_aggregate_cap {
                return Err(PackError::new(
                    PackFailureReason::TotalUncompressedExceeded,
                    Some(entry.name().to_string()),
                    "Archive aggregate uncompressed size exceeds the gate ceiling during raw layout verification",
                ));
            }
        }
        if method == CompressionMethod::Deflated {
            // The validated raw member span is [data_start, real_data_end): a structurally-verified
            // boundary, NOT the declared comp_size. The helper bounds the read against it.
            verify_deflate_full_consumption(
                &mut raw,
                data_start,
                real_data_end,
                comp_size,
                uncomp_size,
            )
            .map_err(|err| {
                PackError::new(
                    PackFailureReason::VerifyFailed,
                    Some(entry.name().to_string()),
                    err,
                )
            })?;
        } else if method != CompressionMethod::Stored {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                Some(entry.name().to_string()),
                "Archive member uses a compression method the gate writer never emits",
            ));
        }
        if method == CompressionMethod::Stored && comp_size != uncomp_size {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                Some(entry.name().to_string()),
                "Archive stored member's compressed size does not equal its uncompressed size",
            ));
        }

        // Advance contiguity past this member's compressed data.
        next_expected = data_start + comp_size;
    }

    // Phase 4 round-5 fix #2 (terminal slack before the central directory): after the last member's
    // compressed data, the central directory must begin IMMEDIATELY (no plaintext gap that a forger
    // could place there while keeping a valid central directory). The zip reader reports the central
    // directory start; require it == next_expected.
    let cd_start = archive.central_directory_start();
    if cd_start != next_expected {
        return Err(PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            "Archive has slack bytes between the last member and the central directory",
        ));
    }

    // Phase 4 round-6 fix (raw central-directory walk): byte-parse the central file headers from
    // cd_start to canonicalize the central control bytes the zip crate merely carries through. For each
    // central record validate the signature, gate-canonical fixed fields, matching name bytes + lengths
    // (name/extra/comment), and require records to be contiguous with no slack between them. The walk
    // advances a raw cursor that must land EXACTLY on the EOCD offset — closing "central end != EOCD".
    // Central file header layout (PKWARE 4.3.12): signature 0x02014b50 (4), version made by (2),
    // version needed (2), flags (2), method (2), mod time (2), mod date (2), CRC (4), comp size (4),
    // uncomp size (4), name len (2), extra len (2), comment len (2), disk start (2), internal attrs
    // (2), external attrs (4), local header offset (4) = 46 fixed bytes, then name + extra + comment.
    const CFH_SIG: u32 = 0x02014b50;
    const CFH_FIXED: usize = 46;
    let mut cd_cursor: u64 = cd_start;
    let mut seen_local_offsets: Vec<u64> = Vec::with_capacity(archive.len());
    for idx in 0..archive.len() {
        let entry = archive.by_index(idx).map_err(|err| {
            PackError::new(
                PackFailureReason::VerifyFailed,
                None,
                format!("Unable to inspect central member {idx}: {err}"),
            )
        })?;
        raw.seek(SeekFrom::Start(cd_cursor)).map_err(|err| {
            PackError::new(
                PackFailureReason::VerifyFailed,
                None,
                format!("Unable to seek central header {idx}: {err}"),
            )
        })?;
        let mut cfh = [0_u8; CFH_FIXED];
        raw.read_exact(&mut cfh).map_err(|err| {
            PackError::new(
                PackFailureReason::VerifyFailed,
                None,
                format!("Unable to read central header {idx}: {err}"),
            )
        })?;
        let c_sig = u32::from_le_bytes([cfh[0], cfh[1], cfh[2], cfh[3]]);
        if c_sig != CFH_SIG {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                None,
                "Archive central file header signature mismatch",
            ));
        }
        // Central version-made-by (bytes 4..6) = host_system << 8 | version_needed. The gate writer
        // emits host system 3 (Unix) with the method-dependent version-needed (20 Deflated / 10
        // Stored). The version-needed field (bytes 6..8) and flags (bytes 8..10) are matched here; the
        // method is gate-canonicalized at the method branch below. (Stale-comment corrected round-7:
        // the host is Unix 3, not MS-DOS 0; the value is method-dependent, not a single 0x0014.)
        let c_version_made_by = u16::from_le_bytes([cfh[4], cfh[5]]);
        let c_version_needed = u16::from_le_bytes([cfh[6], cfh[7]]);
        let c_flags = u16::from_le_bytes([cfh[8], cfh[9]]);
        let c_method = u16::from_le_bytes([cfh[10], cfh[11]]);
        let expected_vmb = expected_version_made_by(entry.compression());
        let expected_vn = expected_version_needed(entry.compression());
        if c_version_made_by != expected_vmb
            || c_version_needed != expected_vn
            || c_flags != GATE_LFH_FLAGS
        {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                Some(entry.name().to_string()),
                "Archive central header version/flags are not gate-canonical",
            ));
        }
        let allowed_u16 = match entry.compression() {
            CompressionMethod::Deflated => Some(8_u16),
            CompressionMethod::Stored => Some(0_u16),
            _ => None,
        };
        if allowed_u16 != Some(c_method) {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                Some(entry.name().to_string()),
                "Archive central-header compression method is not gate-canonical",
            ));
        }
        // Central CRC/sizes must equal the reader-exposed values (defence-in-depth; the reader already
        // derived them from this same central record, so a mismatch means the bytes drifted).
        let c_crc = u32::from_le_bytes([cfh[16], cfh[17], cfh[18], cfh[19]]);
        let c_comp = u32::from_le_bytes([cfh[20], cfh[21], cfh[22], cfh[23]]) as u64;
        let c_uncomp = u32::from_le_bytes([cfh[24], cfh[25], cfh[26], cfh[27]]) as u64;
        if c_crc != entry.crc32() || c_comp != entry.compressed_size() || c_uncomp != entry.size() {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                Some(entry.name().to_string()),
                "Archive central-header CRC/size fields drift from the parsed values",
            ));
        }
        // Phase 4 round-7: central DOS time/date is the FIXED gate-canonical timestamp (the packer
        // pins DateTime::default() = 1980-01-01 00:00:00). Assert the exact value, not merely
        // local==central (a forger patching both to a matching valid DOS datetime would otherwise
        // pass).
        let c_mod_time = u16::from_le_bytes([cfh[12], cfh[13]]);
        let c_mod_date = u16::from_le_bytes([cfh[14], cfh[15]]);
        if (c_mod_time, c_mod_date) != (GATE_DOS_TIME, GATE_DOS_DATE) {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                Some(entry.name().to_string()),
                "Archive central-header DOS time/date is not the gate-canonical fixed timestamp",
            ));
        }
        // Name + extra + comment lengths; the central extra/comment are already rejected via the
        // reader in the member loop, but the raw walk also asserts the name bytes match the local name.
        let c_name_len = u16::from_le_bytes([cfh[28], cfh[29]]) as usize;
        let c_extra_len = u16::from_le_bytes([cfh[30], cfh[31]]) as usize;
        let c_comment_len = u16::from_le_bytes([cfh[32], cfh[33]]) as usize;
        if c_extra_len != 0 || c_comment_len != 0 {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                Some(entry.name().to_string()),
                "Archive central header carries extra/comment bytes (gate archives have none)",
            ));
        }
        // Phase 4 round-7 fix #1: central fixed-header bytes 34..41 (disk-start, internal attrs,
        // external attrs) were skipped — unscanned metadata carriers. The gate packer emits
        // disk_start == 0, internal_attrs == 0, and external_attrs == (permissions << 16) where
        // permissions == S_IFREG | 0o600 (the zip crate stores the Unix mode in the high 16 bits; the
        // host system lives in version-made-by, NOT here). A non-regular mode TYPE (symlink/dir/etc.)
        // is reported as NotRegularFile (its semantic category); otherwise assert the exact gate value.
        let c_disk_start = u16::from_le_bytes([cfh[34], cfh[35]]);
        let c_internal_attrs = u16::from_le_bytes([cfh[36], cfh[37]]);
        let c_external_attrs = u32::from_le_bytes([cfh[38], cfh[39], cfh[40], cfh[41]]);
        const S_IFREG: u32 = 0o100000;
        const S_IFMT: u32 = 0o170000;
        let mode_bits = (c_external_attrs >> 16) & S_IFMT;
        if mode_bits != 0 && mode_bits != S_IFREG {
            return Err(PackError::new(
                PackFailureReason::NotRegularFile,
                Some(entry.name().to_string()),
                "Archive central-header external attributes mark a non-regular-file entry",
            ));
        }
        let expected_external = (S_IFREG | 0o600) << 16;
        if c_disk_start != 0 || c_internal_attrs != 0 || c_external_attrs != expected_external {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                Some(entry.name().to_string()),
                "Archive central-header disk/internal/external attributes are not gate-canonical",
            ));
        }
        if c_name_len != entry.name().len() {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                Some(entry.name().to_string()),
                "Archive central-header name length differs from the parsed name",
            ));
        }
        let mut c_name = vec![0_u8; c_name_len];
        raw.read_exact(&mut c_name).map_err(|err| {
            PackError::new(
                PackFailureReason::VerifyFailed,
                Some(entry.name().to_string()),
                format!("Unable to read central name: {err}"),
            )
        })?;
        if c_name != entry.name().as_bytes() {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                Some(entry.name().to_string()),
                "Archive central-header name bytes differ from the parsed name",
            ));
        }
        // Local-header offset (bytes 42..46): must point at this member's local header as the contiguous
        // layout established. Member idx's local header is at the accumulated offset we already verified
        // contiguously — record the per-member expected offset and assert the central record names it.
        let c_local_off = u32::from_le_bytes([cfh[42], cfh[43], cfh[44], cfh[45]]) as u64;
        seen_local_offsets.push(c_local_off);
        cd_cursor +=
            CFH_FIXED as u64 + c_name_len as u64 + c_extra_len as u64 + c_comment_len as u64;
    }
    // Central-directory end MUST land exactly on the EOCD offset (no slack between the last central
    // record and the EOCD).
    if cd_cursor != file_len - EOCD_MIN_SIZE as u64 {
        return Err(PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            "Archive central directory does not end exactly at the EOCD (slack or truncation)",
        ));
    }
    // The central local-header offsets must be the contiguous 0,2,3,... sequence the local-header walk
    // established (member idx's local header began at the running next_expected at the time).
    let mut expected_lh_off: u64 = 0;
    for (idx, off) in seen_local_offsets.iter().enumerate() {
        if off != &expected_lh_off {
            return Err(PackError::new(
                PackFailureReason::VerifyFailed,
                None,
                format!("Archive central local-header offset for member {idx} is not the contiguous gate value"),
            ));
        }
        // (Re-derive the member's local-header footprint to advance; cheaper: trust the by_index walk,
        // which already validated contiguity. The offsets here are a consistency cross-check.)
        let entry = archive.by_index(idx).map_err(|err| {
            PackError::new(
                PackFailureReason::VerifyFailed,
                None,
                format!("Unable to re-inspect member {idx}: {err}"),
            )
        })?;
        expected_lh_off = entry.data_start() + entry.compressed_size();
    }

    // Phase 4 round-5 fix #2/#3 (EOCD at EOF, no trailing bytes): a gate archive ends with a classic
    // (non-ZIP64) EOCD with zero comment, exactly at EOF. Raw-parse the trailing EOCD: its signature
    // must be at file_len - EOCD_MIN_SIZE, and the file must end there (comment length field == 0).
    // This also rejects any ZIP64 EOCD-locator/record signatures (0x07064b50 / 0x06064b50) that would
    // sit in this control area.
    if file_len < EOCD_MIN_SIZE as u64 {
        return Err(PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            "Archive is smaller than a minimal ZIP EOCD",
        ));
    }
    let eocd_off = file_len - EOCD_MIN_SIZE as u64;
    raw.seek(SeekFrom::Start(eocd_off)).map_err(|err| {
        PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            format!("Unable to seek the EOCD record: {err}"),
        )
    })?;
    let mut eocd = [0_u8; EOCD_MIN_SIZE];
    raw.read_exact(&mut eocd).map_err(|err| {
        PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            format!("Unable to read the EOCD record: {err}"),
        )
    })?;
    let eocd_sig = u32::from_le_bytes([eocd[0], eocd[1], eocd[2], eocd[3]]);
    if eocd_sig != EOCD_SIG {
        return Err(PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            "Archive EOCD signature mismatch or the archive carries trailing bytes/ZIP64 structures",
        ));
    }
    // Phase 4 round-6: validate the WHOLE EOCD fixed field set (bytes 4..19), not just the comment
    // length. A gate archive is single-disk, classic (non-ZIP64), with the central directory at a
    // 32-bit-representable offset, every value matching the walked layout.
    //   bytes 4..6   disk number (must be 0)
    //   bytes 6..8   disk where the central directory starts (must be 0)
    //   bytes 8..10  entries on this disk (must == total entries == archive.len())
    //   bytes 10..12 total entries (must == archive.len())
    //   bytes 12..16 central-directory size (must == cd_cursor - cd_start)
    //   bytes 16..20 central-directory offset (must == cd_start)
    //   bytes 20..22 comment length (must be 0)
    let e_disk = u16::from_le_bytes([eocd[4], eocd[5]]);
    let e_cd_disk = u16::from_le_bytes([eocd[6], eocd[7]]);
    let e_entries_here = u16::from_le_bytes([eocd[8], eocd[9]]);
    let e_total_entries = u16::from_le_bytes([eocd[10], eocd[11]]);
    let e_cd_size = u32::from_le_bytes([eocd[12], eocd[13], eocd[14], eocd[15]]) as u64;
    let e_cd_offset = u32::from_le_bytes([eocd[16], eocd[17], eocd[18], eocd[19]]) as u64;
    let e_comment_len = u16::from_le_bytes([eocd[20], eocd[21]]) as u64;
    let n = archive.len();
    let walked_cd_size = cd_cursor - cd_start;
    if e_disk != 0
        || e_cd_disk != 0
        || e_entries_here as usize != n
        || e_total_entries as usize != n
        || e_cd_size != walked_cd_size
        || e_cd_offset != cd_start
        || e_comment_len != 0
    {
        return Err(PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            "Archive EOCD fixed fields are not gate-canonical (disk/entries/size/offset/comment)",
        ));
    }
    // EOCD must sit exactly where the walked central directory ended (no slack, no trailing bytes).
    if eocd_off != cd_cursor {
        return Err(PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            "Archive EOCD does not begin exactly where the central directory ended",
        ));
    }
    Ok(())
}

// Phase 4 round-7 (last fold): decompress the declared compressed range and require the deflate
// decoder to consume EXACTLY comp_size bytes (catches a plaintext tail inside the declared range);
// AND do it without attacker-amplifiable allocation/work: bound comp_size against the ACTUAL raw member
// span, drop the compressed-size Vec (decode from the file via a `take` reader), and check
// uncomp_size + running total against the gate member/total ceilings BEFORE and DURING decode (which
// run before the later semantic size checks). Returns the error message on a nonzero tail or a ceiling
// breach.
fn verify_deflate_full_consumption(
    raw: &mut File,
    data_start: u64,
    span_end: u64,
    comp_size: u64,
    uncomp_size: u64,
) -> Result<(), String> {
    use flate2::read::DeflateDecoder;
    use std::io::Read;
    // (a) The declared compressed size must fit 32-bit (local-header range) AND must not overrun the
    // actual validated raw member span [data_start, span_end). This bounds the read before any
    // allocation/decode work.
    if comp_size > u64::from(u32::MAX) {
        return Err("Compressed size exceeds the 32-bit local-header range".to_string());
    }
    let available = span_end
        .checked_sub(data_start)
        .ok_or_else(|| "Compressed data range is empty or inverted".to_string())?;
    if comp_size > available {
        return Err(format!(
            "Declared compressed size ({comp_size}) exceeds the actual member span ({available})"
        ));
    }
    // (b) Pre-check the declared UNCOMPRESSED size against the gate per-member ceiling BEFORE decoding,
    // so a zip-bomb cannot force large inflate work.
    let max_member = max_member_bytes();
    if uncomp_size > max_member {
        return Err(format!(
            "Declared uncompressed size ({uncomp_size}) exceeds the per-member ceiling ({max_member})"
        ));
    }
    // (c) Read exactly comp_size bytes from the file (no Vec of attacker-declared size beyond the
    // already-bounded comp_size, which is itself ≤ MAX_MEMBER_BYTES via the span check above + the
    // member-loop size guard). A bounded take-reader feeds the raw deflate decoder directly.
    raw.seek(SeekFrom::Start(data_start))
        .map_err(|e| format!("Unable to seek compressed data: {e}"))?;
    let taken = Read::by_ref(raw).take(comp_size);
    let mut dec = DeflateDecoder::new(taken);
    // (d) Drain into a fixed 8KB counting sink; fail-fast the moment the stream emits more than
    // uncomp_size bytes (a declared-tail trick that inflates past the central-directory size).
    let mut produced: u64 = 0;
    let mut chunk = [0u8; 8 * 1024];
    loop {
        let n = dec
            .read(&mut chunk)
            .map_err(|e| format!("Deflate decode failed: {e}"))?;
        if n == 0 {
            break;
        }
        produced = produced.saturating_add(n as u64);
        if produced > uncomp_size {
            return Err(format!(
                "Decompressed length ({produced}) exceeds the declared uncompressed size ({uncomp_size})"
            ));
        }
    }
    if produced != uncomp_size {
        return Err(format!(
            "Decompressed length ({produced}) differs from the declared uncompressed size ({uncomp_size})"
        ));
    }
    // total_in is the bytes the decoder consumed; it must equal comp_size (no plaintext tail).
    let consumed = dec.total_in();
    if consumed != comp_size {
        return Err(format!(
            "Deflate stream consumed {consumed} bytes but the declared compressed size is {comp_size} (trailing carrier bytes inside the compressed range)"
        ));
    }
    Ok(())
}

fn read_manifest_from_archive(
    file: &mut ZipArchive<File>,
    enforce_content_policy: bool,
) -> Result<Vec<ManifestEntry>, PackError> {
    let entry = file.by_name(MANIFEST_NAME).map_err(|err| {
        PackError::new(
            PackFailureReason::VerifyFailed,
            None,
            format!("Archive manifest is missing or unreadable: {err}"),
        )
    })?;
    // Phase 4 fix D: validate the manifest entry BEFORE reading it. A forged archive could store the
    // gate manifest as a directory, symlink, or other non-regular entry, or as an oversized blob whose
    // bytes we would otherwise read unbounded into memory. (The member loop also type-checks it as
    // defence-in-depth, but this read happens first, so the primary guard belongs here.)
    if entry.is_dir() {
        return Err(PackError::new(
            PackFailureReason::NotRegularFile,
            Some(MANIFEST_NAME.to_string()),
            "Archive manifest entry is a directory",
        ));
    }
    if let Some(mode) = entry.unix_mode() {
        let type_bits = mode & 0o170000;
        if type_bits != 0 && type_bits != 0o100000 {
            return Err(PackError::new(
                PackFailureReason::NotRegularFile,
                Some(MANIFEST_NAME.to_string()),
                "Archive manifest entry is not a regular file",
            ));
        }
    }
    // Bound by the FIXED const, not the per-member test seam `max_member_bytes()`: the manifest is
    // gate-internal metadata (not a user member), a real one is always far below this, and coupling it
    // to the lowerable seam would reject the legitimate manifest whenever a test shrinks the member cap.
    let cap = MAX_MEMBER_BYTES;
    if entry.size() > cap {
        return Err(PackError::new(
            PackFailureReason::VerifyFailed,
            Some(MANIFEST_NAME.to_string()),
            "Archive manifest exceeds maximum size limit",
        ));
    }
    let mut manifest_json = String::new();
    // Bound the actual read too, in case the zip header understates the size (lying header): read at
    // most cap+1 bytes and reject if the manifest overflows the cap.
    entry
        .take(cap.saturating_add(1))
        .read_to_string(&mut manifest_json)
        .map_err(|err| {
            PackError::new(
                PackFailureReason::VerifyFailed,
                Some(MANIFEST_NAME.to_string()),
                format!("Unable to read archive manifest: {err}"),
            )
        })?;
    if manifest_json.len() as u64 > cap {
        return Err(PackError::new(
            PackFailureReason::VerifyFailed,
            Some(MANIFEST_NAME.to_string()),
            "Archive manifest exceeds maximum size limit (declared size understated)",
        ));
    }
    // Phase 4 round-3 (B1): scan the raw manifest bytes for scanner-detectable plaintext BEFORE
    // parsing. The member loop never content-scans the manifest, so without this a forged manifest
    // could carry a secret in its bytes. Combined with `#[serde(deny_unknown_fields)]` on ManifestEntry
    // (only path/size/sha256 accepted; path is independently secret-checked, sha256 is matched), this
    // is defence-in-depth and makes the D8 "manifest bytes are scanned" guarantee concrete.
    let manifest_hits = scan_text_for_secrets(&manifest_json);
    if enforce_content_policy && SECRET_BLOCKING_ENABLED && !manifest_hits.is_empty() {
        return Err(PackError::with_hits(
            PackFailureReason::SecretContent,
            Some(MANIFEST_NAME.to_string()),
            "Secret-looking content rejected in archive manifest".to_string(),
            manifest_hits,
        ));
    }
    let entries: Vec<ManifestEntry> = serde_json::from_str(&manifest_json).map_err(|err| {
        PackError::new(
            PackFailureReason::VerifyFailed,
            Some(MANIFEST_NAME.to_string()),
            format!("Unable to parse archive manifest: {err}"),
        )
    })?;
    // Phase 4 round-2 (non-blocking DoS hardening): bound the manifest ENTRY COUNT, not just its byte
    // size — a manifest of many tiny entries parses into a large Vec before the later member-set
    // mismatch would reject it. A real manifest never lists more than MAX_MEMBER_COUNT members.
    if entries.len() > MAX_MEMBER_COUNT {
        return Err(PackError::new(
            PackFailureReason::MemberCountExceeded,
            Some(MANIFEST_NAME.to_string()),
            format!("Archive manifest lists more than the maximum {MAX_MEMBER_COUNT} members"),
        ));
    }
    Ok(entries)
}

#[cfg(any(test, debug_assertions))]
fn test_mutate_member_after_read(root: &Path, norm: &str) {
    let options = test_options();
    if options.toctou_member.as_deref() != Some(norm) {
        return;
    }
    let path = root.join(norm);
    if let Ok(mut file) = OpenOptions::new().append(true).open(path) {
        let _ = file.write_all(b"x");
        let _ = file.sync_all();
    }
}

#[cfg(not(any(test, debug_assertions)))]
fn test_mutate_member_after_read(_root: &Path, _norm: &str) {}

#[cfg(any(test, debug_assertions))]
fn test_after_archive_close(path: &Path) {
    let options = test_options();
    if options.truncate_after_close {
        if let Ok(file) = OpenOptions::new().write(true).open(path) {
            if let Ok(metadata) = file.metadata() {
                let _ = file.set_len(metadata.len().saturating_sub(1));
                let _ = file.sync_all();
            }
        }
    }
    if options.corrupt_after_close {
        if let Ok(mut file) = OpenOptions::new().write(true).open(path) {
            if file.seek(SeekFrom::Start(0)).is_ok() {
                let _ = file.write_all(b"X");
                let _ = file.sync_all();
            }
        }
    }
    // Simulate a same-uid caller atomically replacing the just-written archive
    // with a byte-identical copy (new inode/ctime) between close and verify.
    // This is the hardest substitution to catch — content, length, and manifest
    // all still match — so it isolates the file-identity binding.
    if options.substitute_after_close {
        let tmp = path.with_extension("subst-copy");
        if fs::copy(path, &tmp).is_ok() {
            let _ = fs::rename(&tmp, path);
        }
    }
}

#[cfg(not(any(test, debug_assertions)))]
fn test_after_archive_close(_path: &Path) {}
