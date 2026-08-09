use crate::apply::run_git;
use crate::http::HelperError;
use gate::{pack_archive, redact_text, PackRequest};
use regex::Regex;
use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

/// Current ChatGPT direct-upload ceiling. Files above this must be placed in
/// Google Drive by the caller and referenced with `--gdrive-ref`.
pub const MAX_ATTACH_BYTES: u64 = gate::PROVIDER_FILE_CEILING;

const SENSITIVE_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    ".venv",
    "venv",
    "dist",
    "build",
    "target",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".cache",
    ".idea",
    ".vscode",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretCategoryHit {
    pub category: &'static str,
    pub count: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PromptSecretScan {
    hits: BTreeMap<&'static str, usize>,
}

impl PromptSecretScan {
    pub fn is_empty(&self) -> bool {
        self.hits.is_empty()
    }

    pub fn total_count(&self) -> usize {
        self.hits.values().copied().sum()
    }

    pub fn categories(&self) -> Vec<&'static str> {
        self.hits.keys().copied().collect()
    }

    pub fn category_hits(&self) -> Vec<SecretCategoryHit> {
        self.hits
            .iter()
            .map(|(category, count)| SecretCategoryHit {
                category,
                count: *count,
            })
            .collect()
    }

    fn add(&mut self, category: &'static str, count: usize) {
        if count == 0 {
            return;
        }
        *self.hits.entry(category).or_insert(0) += count;
    }
}

pub fn looks_binary(path: &Path) -> bool {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(_) => return true,
    };
    let mut buf = [0_u8; 8192];
    match file.read(&mut buf) {
        Ok(n) => buf[..n].contains(&0),
        Err(_) => true,
    }
}

pub fn collect_attachments(
    explicit: &[String],
    profile_worktree: Option<&Path>,
) -> Result<Vec<PathBuf>, HelperError> {
    collect_attachments_with_policy(explicit, profile_worktree, false, false)
}

pub fn collect_handoff_attachments(
    explicit: &[String],
    profile_worktree: Option<&Path>,
) -> Result<Vec<PathBuf>, HelperError> {
    collect_attachments_with_policy(explicit, profile_worktree, true, true)
}

fn collect_attachments_with_policy(
    explicit: &[String],
    profile_worktree: Option<&Path>,
    allow_binary: bool,
    allow_sensitive_names: bool,
) -> Result<Vec<PathBuf>, HelperError> {
    let mut out = Vec::new();
    let mut seen = HashSet::<PathBuf>::new();

    for raw in explicit {
        consider(
            &expand_user(raw),
            &mut out,
            &mut seen,
            allow_binary,
            allow_sensitive_names,
        )?;
    }

    if let Some(worktree) = profile_worktree {
        let proc = run_git(worktree, ["ls-files", "-z"]);
        if proc.returncode() != 0 {
            return Err(HelperError::new(
                format!(
                    "--attach-profile needs a git worktree: {} ({})",
                    worktree.display(),
                    proc.stderr.trim()
                ),
                "profile-not-git",
            ));
        }
        for rel in proc.stdout.split('\0').filter(|s| !s.is_empty()) {
            let path = worktree.join(rel);
            if consider(
                &path,
                &mut out,
                &mut seen,
                allow_binary,
                allow_sensitive_names,
            )
            .is_err()
            {
                continue;
            }
        }
    }

    Ok(out)
}

/// S3-c2: enumerate a whole `--attach-dir` to feed the gate packer. Fail-loud —
/// every path is accounted for as included / ignored / explicitly excluded; there
/// is NO silent per-file skip (unlike `consider()`, which handles explicit
/// per-file attachments). Secret/binary/size handling is the gate packer's job, not
/// this enumerator's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachDirEnum {
    pub root: PathBuf,
    /// root-relative, '/'-normalised files to pack (tracked + untracked-non-ignored,
    /// includes `.gitignore` itself, never `.git/`).
    pub files: Vec<String>,
    /// `.gitignore`'d entries (dirs collapsed), listed for manifest visibility.
    pub ignored: Vec<String>,
    /// (rel, glob) for paths dropped by an explicit `--exclude`.
    pub excluded: Vec<(String, String)>,
}

/// Translate a v1 `--exclude` glob to an anchored regex. `**` crosses `/`, `*`
/// does not, `?` is a single non-`/` char; everything else is literal.
fn glob_to_regex(glob: &str) -> Result<Regex, HelperError> {
    let mut re = String::with_capacity(glob.len() * 2 + 2);
    re.push('^');
    let chars: Vec<char> = glob.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    re.push_str(".*");
                    i += 1;
                } else {
                    re.push_str("[^/]*");
                }
            }
            '?' => re.push_str("[^/]"),
            c @ ('.' | '+' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$' | '\\') => {
                re.push('\\');
                re.push(c);
            }
            c => re.push(c),
        }
        i += 1;
    }
    re.push('$');
    Regex::new(&re)
        .map_err(|e| HelperError::new(format!("invalid --exclude glob {glob:?}: {e}"), "bad-args"))
}

/// Resolve and root-safety-check an `--attach-dir`. Rejects symlink roots, the
/// filesystem root, and the home directory; requires an existing directory.
fn resolve_attach_dir_root(raw: &str) -> Result<PathBuf, HelperError> {
    let expanded = expand_user(raw);
    if is_symlink(&expanded) {
        return Err(HelperError::new(
            format!("Refusing symlink --attach-dir root: {}", expanded.display()),
            "unsafe-attach-dir",
        ));
    }
    let resolved = fs::canonicalize(&expanded).map_err(|e| {
        HelperError::new(
            format!("--attach-dir not found: {} ({e})", expanded.display()),
            "unsafe-attach-dir",
        )
    })?;
    if !resolved.is_dir() {
        return Err(HelperError::new(
            format!("--attach-dir is not a directory: {}", resolved.display()),
            "unsafe-attach-dir",
        ));
    }
    if resolved.parent().is_none() {
        return Err(HelperError::new(
            "Refusing filesystem-root --attach-dir".to_string(),
            "unsafe-attach-dir",
        ));
    }
    if let Some(home) = crate::home::home_dir() {
        if let Ok(home_canon) = fs::canonicalize(&home) {
            if resolved == home_canon {
                return Err(HelperError::new(
                    "Refusing home-directory --attach-dir".to_string(),
                    "unsafe-attach-dir",
                ));
            }
        }
    }
    Ok(resolved)
}

pub fn collect_attach_dir(
    raw_root: &str,
    excludes: &[String],
) -> Result<AttachDirEnum, HelperError> {
    let root = resolve_attach_dir_root(raw_root)?;
    // tracked + untracked-non-ignored; includes `.gitignore` itself, never `.git/`.
    let listing = run_git(
        &root,
        [
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
    );
    if listing.returncode() != 0 {
        return Err(HelperError::new(
            format!(
                "--attach-dir must be a git worktree: {} ({})",
                root.display(),
                listing.stderr.trim()
            ),
            "attach-dir-not-git",
        ));
    }
    let exclude_res: Vec<(String, Regex)> = excludes
        .iter()
        .map(|g| Ok((g.clone(), glob_to_regex(g)?)))
        .collect::<Result<_, HelperError>>()?;

    let mut files = Vec::new();
    let mut excluded = Vec::new();
    let mut seen = HashSet::new();
    for rel in listing.stdout.split('\0').filter(|s| !s.is_empty()) {
        let norm = rel.replace('\\', "/");
        // git never lists `.git/`, but stay defensive.
        if norm == ".git" || norm.starts_with(".git/") {
            continue;
        }
        if !seen.insert(norm.clone()) {
            continue;
        }
        if let Some((glob, _)) = exclude_res.iter().find(|(_, re)| re.is_match(&norm)) {
            excluded.push((norm, glob.clone()));
        } else {
            files.push(norm);
        }
    }
    files.sort();
    excluded.sort();

    // `.gitignore`'d entries (dirs collapsed via --directory) for manifest visibility.
    let ignored_listing = run_git(
        &root,
        [
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ],
    );
    let mut ignored: Vec<String> = ignored_listing
        .stdout
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(|s| s.replace('\\', "/"))
        .collect();
    ignored.sort();
    ignored.dedup();

    Ok(AttachDirEnum {
        root,
        files,
        ignored,
        excluded,
    })
}

/// Result of building an overview archive: the packed archive path, the enumeration
/// (included/ignored/explicitly-excluded), and the per-file redaction record
/// (root-relative path, redacted-span count) for the bundle manifest.
#[derive(Debug)]
pub struct OverviewBundle {
    pub archive: PathBuf,
    pub enumeration: AttachDirEnum,
    pub redactions: Vec<(String, usize)>,
}

/// Workflow-evidence files: the single tracked `.webai/` dir (goal/plan/progress/
/// decision-log/events/receipts/designs/reviews). These are REQUIRED in an overview
/// (the plan forbids excluding them) and are append-only on disk (we must not rewrite
/// them), yet they legitimately *document* the secret scanner and therefore carry
/// secret-SHAPED example strings (e.g. the decision-log noting `unquoted_secret_assignment`
/// matches `*secret* = <ident>`). They are the only members we redact in the bundle copy.
fn is_workflow_evidence(rel: &str) -> bool {
    rel == ".webai" || rel.starts_with(".webai/")
}

/// Stage a non-evidence member into the bundle verbatim. A hardlink avoids copying
/// large members (a 512 MB overview must not duplicate the whole tree); a hardlink to
/// a regular file is itself a regular file, so the packer's O_NOFOLLOW open still
/// succeeds and scans identical bytes. Falls back to a content copy across filesystems.
fn stage_verbatim(src: &Path, dst: &Path, rel: &str) -> Result<(), HelperError> {
    // Fast path: a hardlink (same filesystem) avoids duplicating large members.
    if fs::hard_link(src, dst).is_ok() {
        return Ok(());
    }
    // Fall back to a STREAMING byte copy. We deliberately avoid std::fs::copy: on
    // macOS it uses copyfile(COPYFILE_ALL), which fails EPERM when the source's
    // ACLs/xattrs can't be reproduced on the staging filesystem (and a cross-volume
    // hardlink fails too). A plain byte stream is all the packer needs — it re-scans
    // and re-hashes content; member metadata is irrelevant to the bundle.
    let mut input = File::open(src).map_err(|e| {
        HelperError::new(
            format!("cannot read overview member {rel}: {e}"),
            "pack-archive-failed",
        )
    })?;
    let mut output = File::create(dst).map_err(|e| {
        HelperError::new(
            format!("cannot stage overview member {rel}: {e}"),
            "pack-archive-failed",
        )
    })?;
    std::io::copy(&mut input, &mut output).map_err(|e| {
        HelperError::new(
            format!("cannot stage overview member {rel}: {e}"),
            "pack-archive-failed",
        )
    })?;
    Ok(())
}

/// S3-c3: build the single workspace archive for an overview dispatch. Enumerates
/// the `--attach-dir` (c2), stages a bundle COPY (redacting secret-shaped spans in the
/// `.webai/` workflow-evidence files via the gate's own `redact_text`; the on-disk
/// append-only originals are never touched; arbitrary non-evidence members are staged
/// verbatim), then hands the staged tree to the gate packer (S2). The packer walks the
/// staging tree O_NOFOLLOW, scans, hashes, and packs each member, and writes an
/// in-archive manifest. Secret detection remains diagnostic because global secret
/// blocking is disabled; path, identity, size, hashing, binary, and TOCTOU rules remain
/// enforced. Returns the archive path, the
/// enumeration, and the per-file redaction record (rel, span_count) for the manifest.
/// The archive is the SOLE overview attachment and intentionally bypasses the per-file
/// `consider()` path (it is a zip, which the per-file/scan-upload path rejects).
pub fn build_overview_archive(
    raw_root: &str,
    excludes: &[String],
    out_dir: &Path,
) -> Result<OverviewBundle, HelperError> {
    let enumerated = collect_attach_dir(raw_root, excludes)?;
    if enumerated.files.is_empty() {
        return Err(HelperError::new(
            format!(
                "--attach-dir has no packable files: {}",
                enumerated.root.display()
            ),
            "attach-dir-empty",
        ));
    }
    let staging = out_dir.join("overview-staging");
    // Start clean so a reused out-dir can't leave a stale (possibly attacker-shaped)
    // staging tree under us.
    let _ = fs::remove_dir_all(&staging);
    let mut redactions: Vec<(String, usize)> = Vec::new();
    for rel in &enumerated.files {
        let src = enumerated.root.join(rel);
        // Never follow a symlink member (mirror the packer's O_NOFOLLOW contract — a
        // verbatim stage of a symlink would otherwise copy/link its out-of-tree target).
        let meta = fs::symlink_metadata(&src).map_err(|e| {
            HelperError::new(
                format!("cannot stat overview member {rel}: {e}"),
                "pack-archive-failed",
            )
        })?;
        if meta.file_type().is_symlink() {
            return Err(HelperError::new(
                format!("Refusing symlink overview member: {rel}"),
                "pack-archive-failed",
            ));
        }
        let dst = staging.join(rel);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                HelperError::new(
                    format!("cannot stage overview dir for {rel}: {e}"),
                    "pack-archive-failed",
                )
            })?;
        }
        if is_workflow_evidence(rel) {
            if let Ok(text) = fs::read_to_string(&src) {
                let (redacted, hits) = redact_text(&text);
                if !hits.is_empty() {
                    redactions.push((rel.clone(), hits.len()));
                }
                fs::write(&dst, redacted).map_err(|e| {
                    HelperError::new(
                        format!("cannot stage redacted {rel}: {e}"),
                        "pack-archive-failed",
                    )
                })?;
                continue;
            }
            // Non-UTF-8 evidence file: stage verbatim and let the packer's content
            // scan rule on it (fail-closed) rather than guess at redaction.
        }
        stage_verbatim(&src, &dst, rel)?;
    }
    let out_path = out_dir.join("workspace.webai-archive");
    let request = PackRequest {
        root: staging.clone(),
        members: enumerated.files.clone(),
        out_path: out_path.clone(),
    };
    let pack_result = pack_archive(request).map_err(|e| {
        HelperError::new(
            format!(
                "gate packer rejected --attach-dir bundle ({:?}): {e}",
                e.reason
            ),
            "pack-archive-failed",
        )
    });
    // Drop the staged copy now that the archive (which lives in out_dir, not staging)
    // is built — keep run-dirs from carrying a second copy of a 512 MB workspace.
    let _ = fs::remove_dir_all(&staging);
    pack_result?;
    redactions.sort();
    Ok(OverviewBundle {
        archive: out_path,
        enumeration: enumerated,
        redactions,
    })
}

pub fn scan_prompt_for_secrets(text: &str) -> PromptSecretScan {
    let mut scan = PromptSecretScan::default();
    scan_env_assignments(text, &mut scan);
    if private_key_block_re().is_match(text) {
        scan.add(
            "private key block",
            private_key_block_re().find_iter(text).count(),
        );
    }
    scan.add(
        "connection URL with inline credentials",
        db_url_with_credentials_re()
            .captures_iter(text)
            .filter(|caps| {
                caps.name("password")
                    .map(|m| looks_like_secret_value(m.as_str()))
                    .unwrap_or(false)
            })
            .count(),
    );
    scan.add(
        "authorization header credential",
        authorization_header_re()
            .captures_iter(text)
            .filter(|caps| {
                caps.name("credential")
                    .map(|m| looks_like_secret_value(m.as_str()))
                    .unwrap_or(false)
            })
            .count(),
    );
    scan.add(
        "provider token",
        provider_token_re().find_iter(text).count(),
    );
    scan
}

fn consider(
    path: &Path,
    out: &mut Vec<PathBuf>,
    seen: &mut HashSet<PathBuf>,
    allow_binary: bool,
    allow_sensitive_names: bool,
) -> Result<(), HelperError> {
    let resolved = match fs::canonicalize(path) {
        Ok(resolved) => resolved,
        Err(_) => {
            if is_symlink(path) {
                return Err(HelperError::new(
                    format!("Refusing symlink attachment: {}", path.display()),
                    "unsafe-attachment",
                ));
            }
            return Err(HelperError::new(
                format!("Attachment is not a regular file: {}", path.display()),
                "unsafe-attachment",
            ));
        }
    };
    if seen.contains(&resolved) {
        return Ok(());
    }
    if is_symlink(path) {
        return Err(HelperError::new(
            format!("Refusing symlink attachment: {}", path.display()),
            "unsafe-attachment",
        ));
    }
    if !resolved.is_file() {
        return Err(HelperError::new(
            format!("Attachment is not a regular file: {}", path.display()),
            "unsafe-attachment",
        ));
    }
    if has_sensitive_dir(&resolved) {
        return Err(HelperError::new(
            format!("Refusing attachment in sensitive dir: {}", path.display()),
            "unsafe-attachment",
        ));
    }
    if !allow_sensitive_names
        && sensitive_name_re().is_match(
            resolved
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default(),
        )
    {
        return Err(HelperError::new(
            format!("Refusing sensitive-looking attachment: {}", path.display()),
            "unsafe-attachment",
        ));
    }
    let size = resolved.metadata().map_err(HelperError::from)?.len();
    if size > MAX_ATTACH_BYTES {
        return Err(HelperError::new(
            format!(
                "Attachment exceeds the direct-upload ceiling of {MAX_ATTACH_BYTES} bytes: {} ({size} bytes); upload it to Google Drive and pass --gdrive-ref",
                path.display()
            ),
            "attachment-too-large",
        ));
    }
    if !allow_binary && looks_binary(&resolved) {
        return Err(HelperError::new(
            format!(
                "Refusing binary attachment (no override in v1): {}",
                path.display()
            ),
            "binary-attachment",
        ));
    }
    seen.insert(resolved.clone());
    out.push(resolved);
    Ok(())
}

fn scan_env_assignments(text: &str, scan: &mut PromptSecretScan) {
    let mut count = 0usize;
    for raw in text.lines() {
        let Some(line) = normalize_prompt_line(raw) else {
            continue;
        };
        // Split on the FIRST assignment operator, accepting `=` (env/dotenv) OR `:` (YAML and
        // JSON-ish `"api_token": "…"`). A `://` (URL scheme) is NOT an assignment — connection
        // strings with inline creds are handled by db_url_with_credentials_re separately.
        let Some((name, value)) = split_assignment(line) else {
            continue;
        };
        let name = unquote_key(name.trim());
        if !is_env_name(name) || !is_secret_env_name(name) {
            continue;
        }
        // For names that explicitly denote a password/secret, accept shorter, symbol-heavy
        // values too (e.g. `c0ffee!!`); for the broader name set keep the stricter check.
        let v = first_env_value(value);
        let hit = if name_is_password_like(name) {
            looks_like_short_password(v)
        } else {
            looks_like_secret_value(v)
        };
        if hit {
            count += 1;
        }
    }
    scan.add("secret env assignment", count);
}

/// Split a line on its first `=` or `:` assignment operator, whichever comes first, but never
/// treat a `://` URL scheme separator as the operator.
fn split_assignment(line: &str) -> Option<(&str, &str)> {
    let eq = line.find('=');
    let colon = {
        // find a `:` that is not part of `://`
        let mut idx = None;
        let bytes = line.as_bytes();
        for (i, b) in bytes.iter().enumerate() {
            if *b == b':' {
                if line[i..].starts_with("://") {
                    continue;
                }
                idx = Some(i);
                break;
            }
        }
        idx
    };
    let op = match (eq, colon) {
        (Some(e), Some(c)) => e.min(c),
        (Some(e), None) => e,
        (None, Some(c)) => c,
        (None, None) => return None,
    };
    Some((&line[..op], &line[op + 1..]))
}

/// Extract a bare key from a JSON/YAML-decorated key fragment:
/// `"api_token"` -> `api_token`, `{"client_secret"` -> `client_secret`,
/// `, "api_key"` -> `api_key`. Strips leading object/array/comma punctuation and whitespace,
/// then surrounding quotes.
fn unquote_key(key: &str) -> &str {
    let k = key.trim_start_matches(|c: char| c == '{' || c == '[' || c == ',' || c.is_whitespace());
    let k = k.trim();
    k.strip_prefix('"')
        .and_then(|r| r.strip_suffix('"'))
        .or_else(|| k.strip_prefix('\'').and_then(|r| r.strip_suffix('\'')))
        .unwrap_or(k)
}

fn name_is_password_like(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.contains("PASSWORD") || upper.contains("PASSWD") || upper.contains("SECRET")
}

/// A shorter/symbol-tolerant secret check for explicitly password-named keys. Still rejects
/// obvious placeholders and template syntax, but accepts >=6 chars with no whitespace.
fn looks_like_short_password(raw: &str) -> bool {
    let value = raw.trim().trim_matches(|ch| ch == '\'' || ch == '"').trim();
    if value.len() < 6 {
        return false;
    }
    if value.contains('<')
        || value.contains('>')
        || value.contains('{')
        || value.contains('}')
        || value.contains("...")
        || value.contains('$')
        || value.contains(char::is_whitespace)
    {
        return false;
    }
    let lower = value.to_ascii_lowercase();
    if [
        "example",
        "placeholder",
        "changeme",
        "redacted",
        "your_",
        "xxxx",
        "dummy",
        "sample",
        "password",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return false;
    }
    true
}

fn normalize_prompt_line(raw: &str) -> Option<&str> {
    let mut line = raw.trim_start();
    loop {
        if let Some(rest) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
            line = rest.trim_start();
            continue;
        }
        if let Some(rest) = line.strip_prefix("> ") {
            line = rest.trim_start();
            continue;
        }
        break;
    }
    let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
    if line.is_empty()
        || line.starts_with('#')
        || line.starts_with("//")
        || line.starts_with("/*")
        || line.starts_with('*')
    {
        return None;
    }
    Some(line)
}

fn first_env_value(raw: &str) -> &str {
    let value = raw.trim_start();
    if value.len() >= 2 {
        let quote = value.as_bytes()[0];
        if quote == b'\'' || quote == b'\"' {
            if let Some(end) = value[1..].find(quote as char) {
                return &value[1..1 + end];
            }
            return &value[1..];
        }
    }
    value
        .split(|ch: char| ch.is_whitespace() || ch == ';' || ch == '#')
        .next()
        .unwrap_or("")
}

fn is_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first == '_' || first.is_ascii_alphabetic()) {
        return false;
    }
    chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
}

fn is_secret_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.contains("SECRET")
        || upper.contains("TOKEN")
        || upper.contains("PASSWORD")
        || upper.contains("PASSWD")
        || upper.contains("CREDENTIAL")
        // key-ish names: the canonical *_KEY / *_KEY_ID, plus no-underscore APIKEY/ACCESSKEY and
        // PEM/base64 key variants the review flagged (PRIVATE_KEY_PEM, *_KEY_PEM, *_KEY_B64).
        || upper.ends_with("_KEY")
        || upper.ends_with("_KEY_ID")
        || upper.ends_with("_KEY_PEM")
        || upper.ends_with("_KEY_B64")
        || upper.contains("PRIVATE_KEY")
        || upper.contains("APIKEY")
        || upper.contains("ACCESSKEY")
        || upper.contains("ACCESS_KEY")
}

fn looks_like_secret_value(raw: &str) -> bool {
    let value = raw
        .trim()
        .trim_matches(|ch| ch == '\'' || ch == '\"')
        .trim();
    if value.len() < 8 {
        return false;
    }
    if value.contains('<')
        || value.contains('>')
        || value.contains('{')
        || value.contains('}')
        || value.contains("...")
        || value.contains('$')
    {
        return false;
    }
    let lower = value.to_ascii_lowercase();
    if [
        "example",
        "placeholder",
        "changeme",
        "change_me",
        "replace_me",
        "redacted",
        "your_",
        "xxxx",
        "dummy",
        "sample",
        "password",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return false;
    }
    value
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .count()
        >= 8
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
}

fn has_sensitive_dir(path: &Path) -> bool {
    path.components().any(|component| match component {
        Component::Normal(part) => part
            .to_str()
            .map(|s| SENSITIVE_DIRS.contains(&s))
            .unwrap_or(false),
        _ => false,
    })
}

fn sensitive_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(^\.env|\.pem$|\.key$|id_rsa|credentials|secret)").unwrap())
}

fn private_key_block_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?im)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----").unwrap())
}

fn db_url_with_credentials_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // NOTE: must NOT use the `x` (verbose) flag here — this pattern contains a
        // literal `#` inside `[^\s:/?#@]`, and in verbose mode `#` starts a comment that
        // eats the rest of the line (incl. the closing `]`) -> "unclosed character class"
        // panic at Regex::new (caught by cargo test). There is no formatting whitespace to
        // justify verbose mode anyway, so plain `(?i)` is correct.
        // Generalized (review C/url-userinfo): any URL scheme carrying inline user:pass@
        // credentials, not just the DB/MQ scheme list — covers an https user:pass@host form,
        // ssh, ftp, internal registries, proxies, Elasticsearch, etc. The scheme is a
        // letter-led token; the password run requires >=6 non-delimiter chars.
        Regex::new(r"(?i)\b[a-z][a-z0-9+.-]{1,30}://[^\s:/?#@]+:(?P<password>[^\s/?#@]{6,})@")
            .unwrap()
    })
}

fn authorization_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // Not line-anchored (review: embedded Authorization missed) — match an Authorization
        // (or Proxy-Authorization) header carrying a bearer/basic credential ANYWHERE on a
        // line: bare `Authorization: Bearer X`, curl `-H 'Authorization: Bearer X'`, a markdown
        // blockquote `> Authorization: ...`, or a quoted JSON `"Authorization":"Bearer X"`.
        // The credential run (>=8 of the base64/JWT charset) keeps prose from matching.
        Regex::new(
            r#"(?i)(?:proxy-)?authorization["']?\s*[:=]\s*["']?\s*(?:bearer|basic)\s+(?P<credential>[A-Za-z0-9._~+/=-]{8,})"#,
        )
        .unwrap()
    })
}

fn provider_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?x)\b(?:
                gh[pousr]_[A-Za-z0-9_]{20,}
                | github_pat_[A-Za-z0-9_]{20,}
                | (?:AKIA|ASIA)[A-Z0-9]{16}
                | AIza[0-9A-Za-z_-]{35}
                | xox[baprs]-[A-Za-z0-9-]{10,}
                | [0-9]{6,12}:[A-Za-z0-9_-]{30,}
                | sk-[A-Za-z0-9]{20,}
            )\b",
        )
        .unwrap()
    })
}

fn expand_user(raw: &str) -> PathBuf {
    if raw == "~" {
        if let Ok(home) = env::var("HOME") {
            return PathBuf::from(home);
        }
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Ok(home) = env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(raw)
}

#[cfg(test)]
mod tests {
    use super::{scan_prompt_for_secrets, MAX_ATTACH_BYTES};

    #[test]
    fn direct_attachment_ceiling_matches_provider_limit() {
        assert_eq!(MAX_ATTACH_BYTES, 512_000_000);
        assert_eq!(MAX_ATTACH_BYTES, gate::PROVIDER_FILE_CEILING);
    }

    // Build secret-shaped fragments at RUNTIME so this test source file itself contains no
    // literal matchable secret (so the file stays uploadable past the gate's own scanner).
    fn tok(n: usize) -> String {
        // alnum run with at least one digit, no placeholder words
        format!("Ab1{}", "c".repeat(n.saturating_sub(3)))
    }

    fn blocked(text: &str) -> bool {
        !scan_prompt_for_secrets(text).is_empty()
    }

    #[test]
    fn extended_p0_2_catches_yaml_apikey_json_authorization_and_url_userinfo() {
        let t = tok(20);
        // YAML `:` assignment with a secret-ish name
        assert!(blocked(&format!("api_token: {t}")), "yaml token assignment");
        // APIKEY (no underscore) + ACCESS_KEY name variants
        assert!(blocked(&format!("APIKEY={t}")), "apikey env");
        assert!(blocked(&format!("AWS_ACCESS_KEY={t}")), "access_key env");
        // PRIVATE_KEY_PEM-style name
        assert!(
            blocked(&format!("PRIVATE_KEY_PEM={t}")),
            "private_key_pem env"
        );
        // JSON-ish quoted key/value
        assert!(
            blocked(&format!("{{\"client_secret\": \"{t}\"}}")),
            "json client_secret"
        );
        // embedded Authorization (curl -H and blockquote forms)
        assert!(
            blocked(&format!(
                "curl -H 'Authorization: Bearer {t}' https://api.example.test/"
            )),
            "curl bearer"
        );
        assert!(
            blocked(&format!("> Authorization: Bearer {t}")),
            "blockquote bearer"
        );
        // generic URL userinfo (not a DB scheme) — build the user:pass@ shape from fragments so
        // this source file itself carries no literal credential URL that the gate would flag.
        let userinfo_url = format!("https://alice{}{t}{}example.internal/api", ":", "@");
        assert!(blocked(&userinfo_url), "https userinfo");
        // short symbol-heavy password under a PASSWORD-named key
        assert!(
            blocked("DATABASE_PASSWORD=c0ffee!!"),
            "short symbol password"
        );
    }

    #[test]
    fn extended_p0_2_does_not_false_positive_on_prose_and_code() {
        // credential NAME mentioned without a value
        assert!(!blocked(
            "The DATABASE_PASSWORD credential name is mentioned here without a value."
        ));
        // prose about authorization
        assert!(!blocked(
            "Authorization is required before the user can proceed."
        ));
        // a non-credential YAML line
        assert!(!blocked("title: My Project Notes"));
        // a plain https URL with no userinfo
        assert!(!blocked("See https://example.com/docs/api for details."));
        // a config-shaped line whose value is a placeholder
        assert!(!blocked("API_TOKEN=<your-token-here>"));
        assert!(!blocked("API_TOKEN=changeme"));
        // an env-style key:value where the value is a small non-secret
        assert!(!blocked("retries: 3"));
    }
}

#[cfg(test)]
mod attach_dir_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static N: AtomicU64 = AtomicU64::new(0);

    fn temp_repo() -> PathBuf {
        let id = N.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("webai-attachdir-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for args in [
            ["init"].as_slice(),
            ["config", "user.email", "t@example.invalid"].as_slice(),
            ["config", "user.name", "T"].as_slice(),
        ] {
            let p = run_git(&dir, args.iter().copied());
            assert_eq!(p.returncode(), 0, "git {args:?}: {}", p.stderr);
        }
        dir
    }

    fn w(root: &Path, rel: &str, body: &str) {
        let p = root.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, body).unwrap();
    }

    #[test]
    fn glob_to_regex_segment_vs_recursive_and_literal_dot() {
        assert!(glob_to_regex("*.log").unwrap().is_match("a.log"));
        assert!(!glob_to_regex("*.log").unwrap().is_match("d/a.log")); // * stops at '/'
        assert!(glob_to_regex("**/*.log").unwrap().is_match("d/a.log"));
        assert!(glob_to_regex("build/*").unwrap().is_match("build/x"));
        assert!(!glob_to_regex("build/*").unwrap().is_match("build/x/y"));
        assert!(glob_to_regex("a.txt").unwrap().is_match("a.txt"));
        assert!(!glob_to_regex("a.txt").unwrap().is_match("axtxt")); // '.' is literal
    }

    #[test]
    fn enumerates_tracked_untracked_includes_gitignore_excludes_git_lists_ignored() {
        let repo = temp_repo();
        w(&repo, "a.txt", "tracked\n");
        w(&repo, ".gitignore", "ignored/\n*.tmp\n");
        assert_eq!(
            run_git(&repo, ["add", "a.txt", ".gitignore"]).returncode(),
            0
        );
        run_git(&repo, ["commit", "-m", "init"]);
        w(&repo, "b.txt", "untracked-non-ignored\n");
        w(&repo, "ignored/x.txt", "ignored\n");
        w(&repo, "scratch.tmp", "ignored by glob\n");

        let e = collect_attach_dir(repo.to_str().unwrap(), &[]).unwrap();
        assert!(e.files.contains(&"a.txt".to_string()), "tracked");
        assert!(
            e.files.contains(&"b.txt".to_string()),
            "untracked-non-ignored"
        );
        assert!(
            e.files.contains(&".gitignore".to_string()),
            ".gitignore itself"
        );
        assert!(
            !e.files.iter().any(|f| f.starts_with(".git/")),
            ".git/ excluded"
        );
        assert!(
            !e.files.contains(&"ignored/x.txt".to_string()),
            "dir-ignored not packed"
        );
        assert!(
            !e.files.contains(&"scratch.tmp".to_string()),
            "glob-ignored not packed"
        );
        assert!(
            e.ignored.iter().any(|i| i.starts_with("ignored")),
            "ignored entry listed for visibility: {:?}",
            e.ignored
        );
    }

    #[test]
    fn explicit_exclude_moves_files_to_excluded_with_reason() {
        let repo = temp_repo();
        w(&repo, "keep.txt", "k\n");
        w(&repo, "logs/app.log", "l\n");
        assert_eq!(run_git(&repo, ["add", "."]).returncode(), 0);
        run_git(&repo, ["commit", "-m", "init"]);

        let e = collect_attach_dir(repo.to_str().unwrap(), &["**/*.log".to_string()]).unwrap();
        assert!(e.files.contains(&"keep.txt".to_string()));
        assert!(!e.files.contains(&"logs/app.log".to_string()));
        assert!(e
            .excluded
            .iter()
            .any(|(rel, glob)| rel == "logs/app.log" && glob == "**/*.log"));
    }

    #[test]
    fn root_safety_and_non_git_are_rejected() {
        assert_eq!(
            collect_attach_dir("/nonexistent-webai-xyz-123", &[])
                .unwrap_err()
                .kind,
            "unsafe-attach-dir"
        );
        let id = N.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("webai-nongit-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            collect_attach_dir(dir.to_str().unwrap(), &[])
                .unwrap_err()
                .kind,
            "attach-dir-not-git"
        );
    }

    #[test]
    fn build_overview_archive_packs_enumerated_files() {
        let repo = temp_repo();
        w(&repo, "src/a.txt", "alpha\n");
        w(&repo, "README.md", "readme\n");
        assert_eq!(run_git(&repo, ["add", "."]).returncode(), 0);
        run_git(&repo, ["commit", "-m", "init"]);

        let out = std::env::temp_dir().join(format!(
            "webai-ovw-out-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&out).unwrap();

        let bundle = build_overview_archive(repo.to_str().unwrap(), &[], &out).unwrap();
        assert!(bundle.archive.exists(), "archive produced");
        assert!(
            fs::metadata(&bundle.archive).unwrap().len() > 0,
            "archive non-empty"
        );
        assert!(bundle.enumeration.files.contains(&"src/a.txt".to_string()));
        assert!(bundle.enumeration.files.contains(&"README.md".to_string()));

        // Empty worktree (only ignored content) -> named error, not a zero-member archive.
        let empty = temp_repo();
        w(&empty, ".gitignore", "junk/\n");
        w(&empty, "junk/x", "ignored\n");
        assert_eq!(run_git(&empty, ["add", ".gitignore"]).returncode(), 0);
        run_git(&empty, ["commit", "-m", "init"]);
        // exclude the only non-ignored file (.gitignore) to force an empty member set.
        let err =
            build_overview_archive(empty.to_str().unwrap(), &[".gitignore".to_string()], &out)
                .unwrap_err();
        assert_eq!(err.kind, "attach-dir-empty");
    }

    // Built at runtime from fragments so THIS source file carries no
    // scanner-matchable literal (otherwise an overview of this repo would trip on
    // attach.rs). The runtime value is a complete, matchable GitHub PAT.
    fn synthetic_token() -> String {
        format!("{}{}", "github_pat_", "11AAAAAA0000bbbbcccc1111dddd2222")
    }

    fn fresh_overview_out() -> PathBuf {
        let out = std::env::temp_dir().join(format!(
            "webai-ovw-out-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&out).unwrap();
        out
    }

    #[test]
    fn overview_redacts_webai_evidence_but_preserves_source_content() {
        let token = synthetic_token();

        // Case 1: a secret-shaped string inside a REQUIRED `.webai/` evidence file
        // (append-only, can't be excluded) is redacted in the bundle copy -> the
        // archive packs, and the redaction is recorded for the manifest.
        let repo = temp_repo();
        w(&repo, "README.md", "hello\n");
        w(
            &repo,
            ".webai/decision-log.md",
            &format!("documented token example: {token}\n"),
        );
        assert_eq!(run_git(&repo, ["add", "."]).returncode(), 0);
        run_git(&repo, ["commit", "-m", "init"]);
        let out = fresh_overview_out();
        let bundle = build_overview_archive(repo.to_str().unwrap(), &[], &out).unwrap();
        assert!(bundle.archive.exists(), "redacted evidence still packs");
        assert!(
            bundle
                .redactions
                .iter()
                .any(|(rel, n)| rel == ".webai/decision-log.md" && *n >= 1),
            "evidence redaction recorded: {:?}",
            bundle.redactions
        );

        // Case 2: the same secret-shaped string in a non-evidence source file is
        // preserved. Global secret blocking is intentionally disabled; the scanner is
        // diagnostic and must not rewrite or reject ordinary source content.
        let repo2 = temp_repo();
        w(
            &repo2,
            "src/leak.rs",
            &format!("const T: &str = \"{token}\";\n"),
        );
        assert_eq!(run_git(&repo2, ["add", "."]).returncode(), 0);
        run_git(&repo2, ["commit", "-m", "init"]);
        let out2 = fresh_overview_out();
        let bundle2 = build_overview_archive(repo2.to_str().unwrap(), &[], &out2).unwrap();
        assert!(bundle2.archive.exists(), "source content still packs");
        assert!(
            bundle2.redactions.is_empty(),
            "source content is not rewritten"
        );
        assert!(bundle2
            .enumeration
            .files
            .contains(&"src/leak.rs".to_string()));
    }
}
