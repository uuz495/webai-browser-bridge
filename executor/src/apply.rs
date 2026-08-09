use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};
use thiserror::Error;
use zip::ZipArchive;

#[derive(Debug, Clone, Serialize, Deserialize, Error)]
#[error("{message}")]
pub struct ApplyError {
    pub message: String,
    pub kind: String,
}

impl ApplyError {
    pub fn new(message: impl Into<String>, kind: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: kind.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitOutput {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

impl GitOutput {
    pub fn success(&self) -> bool {
        self.status == 0
    }

    pub fn returncode(&self) -> i32 {
        self.status
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApplyReport {
    pub ok: bool,
    pub method: String,
    pub worktree: String,
    pub head_before: Option<String>,
    pub applied_files: Vec<String>,
    pub patch: String,
    pub post_diff: String,
    pub post_diff_stat: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExtractedZipEntry {
    pub member: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ZipReconcileReport {
    pub checked: Vec<String>,
    pub zip_files: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShaReconcileReport {
    pub checked: Vec<String>,
}

/// Build-time context recorded at submit so apply can detect *base drift* — i.e. the worktree
/// the patch is applied to differing from the file versions Pro actually diffed against. The
/// inline unified diff stays the source of truth (patch-as-truth); this is a focused guard that
/// the base has not moved out from under that diff.
///
/// - `base_head`: the worktree's `git rev-parse HEAD` at brief-build time (None if unknown).
/// - `preimages`: repo-relative path -> sha256 of the file's content as attached/submitted, for
///   every attached file that lived inside the worktree.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BuildContext {
    #[serde(default)]
    pub base_head: Option<String>,
    #[serde(default)]
    pub preimages: BTreeMap<String, String>,
}

const BUILD_CONTEXT_FILE: &str = "build-context.json";

const WS_PREFIX: &str = "workspace";
const ARTIFACT_PREFIX: &str = "artifact";
const ZIP_MAX_TOTAL: u64 = 200 * 1024 * 1024;

fn diff_git_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^diff --git a/(?P<a>.+?) b/(?P<b>.+)$").unwrap())
}

fn hunk_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^@@ -\d+(?:,\d+)? \+\d+(?:,\d+)? @@").unwrap())
}

fn elision_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // Only flag a STANDALONE elision placeholder (whitespace/boundary-bounded "..."/"⋯",
        // or an explicit <elided|omitted|...> marker) — NOT an ellipsis embedded in a string or
        // identifier (e.g. a context line `warn("...waiting for answer...")`). git apply is the
        // real validator, so a genuinely-elided hunk still fails there.
        Regex::new(r"(?i)((?:^|[^\w])(?:\.\.\.|⋯)(?:[^\w]|$)|<\s*(?:elided|omitted|truncated|snip|unchanged)\b)").unwrap()
    })
}

fn fence_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)```(?:diff|patch)\s*\n(?P<body>.*?)(?:\n```|\z)").unwrap())
}

fn sha_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-fA-F]{64}$").unwrap())
}

fn table_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\.[\w]+$").unwrap())
}

fn sha_row_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?P<sha>[0-9a-fA-F]{64}).*?\b(?P<path>[\w./\-]+\.[\w]+)\b").unwrap()
    })
}

fn sha_row_re2() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?P<path>[\w./\-]+\.[\w]+).*?(?P<sha>[0-9a-fA-F]{64})").unwrap())
}

pub fn run_git<I, S>(root: &Path, args: I) -> GitOutput
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut cmd = secure_git_command(root);
    for arg in args {
        cmd.arg(arg);
    }
    match cmd.output() {
        Ok(output) => GitOutput {
            status: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        },
        Err(err) => GitOutput {
            status: -1,
            stdout: String::new(),
            stderr: err.to_string(),
        },
    }
}

/// Construct a Git command with no inherited Git/SSH transport controls, no hooks, and no
/// system/global configuration. Repository-local configuration remains available for ordinary
/// object/ref operations. Trust-boundary network operations must run from a fresh owner-private
/// repository; validating a URL does not make the caller repository's mutable config trustworthy.
pub fn secure_git_command(root: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        // `std::fs::canonicalize` returns a verbatim `\\?\` path on Windows.
        // Git for Windows accepts normal absolute paths but can reject that
        // namespace for temporary worktrees, reporting a misleading permission
        // error.  Keep canonical paths for our own containment checks and only
        // translate at the external Git CLI boundary.
        .arg(git_cli_path(root))
        .arg("-c")
        .arg("core.hooksPath=/dev/null")
        .arg("-c")
        .arg("credential.helper=")
        .arg("-c")
        .arg("core.askPass=")
        .arg("-c")
        .arg("http.proxy=")
        .arg("-c")
        .arg("http.extraHeader=");

    cmd.env_clear();
    for name in ["PATH", "HOME", "TMPDIR", "LANG", "LC_ALL"] {
        if let Some(value) = env::var_os(name) {
            cmd.env(name, value);
        }
    }
    #[cfg(windows)]
    for name in [
        "SYSTEMROOT",
        "WINDIR",
        "TEMP",
        "TMP",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
    ] {
        if let Some(value) = env::var_os(name) {
            cmd.env(name, value);
        }
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "https:ssh:file")
        // Ignore user SSH config and any inherited SSH command while retaining standard identity
        // file lookup under HOME. The explicit hostname prevents a Host github.com rewrite.
        .env(
            "GIT_SSH_COMMAND",
            "/usr/bin/ssh -F /dev/null -o ClearAllForwardings=yes -o HostName=github.com",
        );
    cmd
}

fn git_cli_path(root: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let raw = root.as_os_str().to_string_lossy();
        if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = raw.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    root.to_path_buf()
}

pub fn git_root(worktree: &Path) -> Result<PathBuf, ApplyError> {
    let proc = run_git(worktree, ["rev-parse", "--show-toplevel"]);
    if proc.status != 0 {
        return Err(ApplyError::new(
            format!(
                "--worktree must be inside a git worktree: {} ({})",
                worktree.display(),
                proc.stderr.trim()
            ),
            "apply-not-git-worktree",
        ));
    }
    let root = PathBuf::from(proc.stdout.trim());
    Ok(fs::canonicalize(&root).unwrap_or(root))
}

pub fn require_clean_worktree(root: &Path) -> Result<String, ApplyError> {
    let proc = run_git(root, ["status", "--porcelain", "--untracked-files=all"]);
    if proc.status != 0 {
        return Err(ApplyError::new(
            format!(
                "Could not inspect git worktree cleanliness: {} ({})",
                root.display(),
                proc.stderr.trim()
            ),
            "apply-git-status-failed",
        ));
    }
    if !proc.stdout.trim().is_empty() {
        return Err(ApplyError::new(
            format!(
                "Refusing to apply to a dirty git worktree. Commit or stash existing changes first so the applied diff represents only this implementation. Dirty status:\n{}",
                proc.stdout.trim()
            ),
            "apply-dirty-worktree",
        ));
    }
    Ok(format!("{}{}", proc.stdout, proc.stderr))
}

pub fn git_head(root: &Path) -> Option<String> {
    let proc = run_git(root, ["rev-parse", "HEAD"]);
    if proc.status == 0 {
        Some(proc.stdout.trim().to_string())
    } else {
        None
    }
}

pub fn git_path_tracked(root: &Path, rel: &str) -> bool {
    run_git(root, ["ls-files", "--error-unmatch", "--", rel]).status == 0
}

pub fn git_no_index_file_diff(root: &Path, rel: &str, stat: bool) -> String {
    let mut args: Vec<OsString> = vec![OsString::from("diff"), OsString::from("--no-index")];
    if stat {
        args.push(OsString::from("--stat"));
    }
    args.push(OsString::from("--"));
    args.push(OsString::from("/dev/null"));
    args.push(OsString::from(rel));
    let proc = run_git(root, args);
    if proc.status != 0 && proc.status != 1 {
        String::new()
    } else {
        proc.stdout
    }
}

pub fn rollback_to_clean(root: &Path) {
    let _ = run_git(root, ["reset", "--hard"]);
    let _ = run_git(root, ["clean", "-fd"]);
}

/// Persist the recorded [`BuildContext`] to `<out_dir>/build-context.json`. Best-effort additive
/// metadata: it never blocks the apply path, but a write failure is surfaced so it is not lost.
pub fn write_build_context(out_dir: &Path, ctx: &BuildContext) -> Result<PathBuf, ApplyError> {
    let out_dir = resolve_for_output(&expand_user(out_dir));
    fs::create_dir_all(&out_dir).map_err(|err| ApplyError::new(err.to_string(), "apply-failed"))?;
    let path = out_dir.join(BUILD_CONTEXT_FILE);
    let text = serde_json::to_string_pretty(ctx)
        .map_err(|err| ApplyError::new(err.to_string(), "helper-error"))?;
    write_text(&path, &format!("{text}\n"), "apply-failed")?;
    Ok(path)
}

/// Load the [`BuildContext`] recorded at submit time, if present and parseable. Returns `None` for
/// a legacy / pre-format run (no file) or an unreadable/unparseable file, so the caller transparently
/// falls back to today's behavior (no base-drift gate) instead of erroring.
pub fn load_build_context(out_dir: &Path) -> Option<BuildContext> {
    let path = out_dir.join(BUILD_CONTEXT_FILE);
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// A single file touched by a unified diff, classified by whether it CREATES a new file
/// (`--- /dev/null`) or modifies/deletes an existing one. The path is repo-relative (the `a/` or
/// `b/` prefix stripped).
#[derive(Debug, Clone, PartialEq, Eq)]
enum TouchedFile {
    New(String),
    Existing(String),
}

/// Classify the files a unified diff touches by reading its `--- ` / `+++ ` header pairs. The diff
/// is already validated by [`validate_unified_diff`] before this runs, so every header is either
/// `/dev/null` or `a/`,`b/`-prefixed. A file whose old side is `/dev/null` is a NEW file; otherwise
/// it modifies (or deletes) an existing file.
fn classify_touched_files(diff_text: &str) -> Vec<TouchedFile> {
    let lines = split_lines_py(diff_text);
    let mut out: Vec<TouchedFile> = Vec::new();
    let mut i = 0usize;
    let n = lines.len();
    while i < n {
        let line = lines[i];
        if line.starts_with("--- ") && i + 1 < n && lines[i + 1].starts_with("+++ ") {
            let a = line[4..].trim();
            let b = lines[i + 1][4..].trim();
            let a_devnull = a == "/dev/null";
            let b_devnull = b == "/dev/null";
            let entry = if a_devnull && !b_devnull {
                strip_ab_prefix(b).map(TouchedFile::New)
            } else if !a_devnull {
                strip_ab_prefix(a)
                    .or_else(|| strip_ab_prefix(b))
                    .map(TouchedFile::Existing)
            } else {
                None
            };
            if let Some(entry) = entry {
                if !out.contains(&entry) {
                    out.push(entry);
                }
            }
            i += 2;
            continue;
        }
        i += 1;
    }
    out
}

fn strip_ab_prefix(raw: &str) -> Option<String> {
    let p = raw.trim();
    if p == "/dev/null" {
        return None;
    }
    let stripped = p
        .strip_prefix("a/")
        .or_else(|| p.strip_prefix("b/"))
        .unwrap_or(p);
    let stripped = stripped.replace('\\', "/");
    if stripped.is_empty() {
        None
    } else {
        Some(stripped)
    }
}

/// Base-drift gate (additive). Verifies the worktree the patch is about to apply to still matches
/// the file versions Pro diffed against, as recorded in the [`BuildContext`].
///
/// - Fast path: if the worktree HEAD equals the recorded `base_head`, the base is unchanged → OK.
/// - If `base_head` is absent (could not be recorded), there is nothing to compare → behave as
///   today (no gate).
/// - Otherwise HEAD has moved. For each MODIFIED existing file the diff touches, require the current
///   sha256 to equal the recorded preimage; for a NEW file (`--- /dev/null`) require the target path
///   to be ABSENT in the worktree. A touched modified file with no recorded preimage cannot be
///   verified → `apply-base-drift` (manual apply).
pub fn base_drift_gate(root: &Path, diff_text: &str, ctx: &BuildContext) -> Result<(), ApplyError> {
    let Some(base_head) = ctx
        .base_head
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        // No recorded base to compare against — behave as today (legacy / unknown).
        return Ok(());
    };
    if git_head(root).as_deref() == Some(base_head) {
        // Fast path: the base Pro saw is still HEAD; nothing drifted.
        return Ok(());
    }
    for touched in classify_touched_files(diff_text) {
        match touched {
            TouchedFile::New(rel) => {
                if root.join(&rel).exists() {
                    return Err(ApplyError::new(
                        format!(
                            "base-drift: new file {rel:?} already exists in the worktree (base moved since submit); rebase or re-run so the diff applies to the base Pro saw"
                        ),
                        "apply-base-drift",
                    ));
                }
            }
            TouchedFile::Existing(rel) => {
                let Some(expected) = ctx.preimages.get(&rel) else {
                    return Err(ApplyError::new(
                        format!(
                            "base-drift: cannot verify {rel:?} against the version Pro saw (no recorded preimage and HEAD moved since submit); rebase or re-run"
                        ),
                        "apply-base-drift",
                    ));
                };
                let target = root.join(&rel);
                if !target.exists() {
                    return Err(ApplyError::new(
                        format!(
                            "base-drift: {rel:?} is missing in the worktree but Pro diffed against it (base moved since submit); rebase or re-run"
                        ),
                        "apply-base-drift",
                    ));
                }
                let actual = sha256_file(&target)?;
                if actual.to_lowercase() != expected.to_lowercase() {
                    return Err(ApplyError::new(
                        format!(
                            "base-drift: {rel:?} changed since Pro diffed against it (base moved since submit); rebase or re-run so the patch applies to the version Pro saw"
                        ),
                        "apply-base-drift",
                    ));
                }
            }
        }
    }
    Ok(())
}

pub struct WorktreeLock {
    lock_path: PathBuf,
    file: Option<File>,
}

impl WorktreeLock {
    pub fn new(root: &Path, timeout_s: f64, poll_s: f64) -> Result<Self, ApplyError> {
        let root_resolved = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let mut hasher = Sha256::new();
        hasher.update(root_resolved.to_string_lossy().as_bytes());
        let digest = hex::encode(hasher.finalize());
        let sha16 = &digest[..16];
        let tmp = env::temp_dir();
        let lock_path = tmp.join(format!("webai-apply-{sha16}.lock"));
        let deadline = Instant::now() + Duration::from_secs_f64(timeout_s.max(0.0));
        loop {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            options.mode(0o600);
            match options.open(&lock_path) {
                Ok(mut file) => {
                    let _ = file.write_all(format!("pid={}\n", std::process::id()).as_bytes());
                    return Ok(Self {
                        lock_path,
                        file: Some(file),
                    });
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    if Instant::now() >= deadline {
                        return Err(ApplyError::new(
                            format!(
                                "Another apply holds the worktree lock: {}. Wait for it to finish or remove the stale lock.",
                                lock_path.display()
                            ),
                            "apply-locked",
                        ));
                    }
                    thread::sleep(Duration::from_secs_f64(poll_s.max(0.0)));
                }
                Err(err) => return Err(ApplyError::new(err.to_string(), "apply-failed")),
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.lock_path
    }
}

impl Drop for WorktreeLock {
    fn drop(&mut self) {
        let _ = self.file.take();
        let _ = fs::remove_file(&self.lock_path);
    }
}

/// Split text on the same boundary set as Python's `str.splitlines()`, so the
/// strict diff validator cannot be bypassed by smuggling a narrative line behind
/// a non-`\n` Unicode line separator. Rust's `str::lines()` only breaks on `\n`
/// and `\r\n`; Python additionally breaks on VT (\x0b), FF (\x0c), FS/GS/RS
/// (\x1c-\x1e), NEL (\u{85}), LS (\u{2028}), and PS (\u{2029}). A bare `\r` is
/// also a boundary. Mirrors apply_artifact.py's reliance on `.splitlines()`.
fn split_lines_py(text: &str) -> Vec<&str> {
    let bytes_len = text.len();
    let mut out: Vec<&str> = Vec::new();
    let mut start = 0usize;
    let mut it = text.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        let is_break = matches!(
            c,
            '\n' | '\r'
                | '\u{0b}'
                | '\u{0c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        );
        if !is_break {
            continue;
        }
        out.push(&text[start..i]);
        // Treat "\r\n" as a single boundary, matching splitlines().
        if c == '\r' {
            if let Some(&(_, '\n')) = it.peek() {
                it.next();
            }
        }
        start = match it.peek() {
            Some(&(j, _)) => j,
            None => bytes_len,
        };
    }
    if start < bytes_len {
        out.push(&text[start..]);
    }
    out
}

pub fn extract_diffs_from_reply(reply_text: &str) -> Result<String, ApplyError> {
    let mut blocks: Vec<String> = Vec::new();
    for caps in fence_re().captures_iter(reply_text) {
        let body_raw = caps.name("body").map(|m| m.as_str()).unwrap_or("");
        let body = body_raw.trim_matches('\n');
        if body.contains("```") {
            return Err(ApplyError::new(
                "Unterminated diff code fence in reply.",
                "apply-bad-diff",
            ));
        }
        if !body.trim().is_empty() {
            blocks.push(body.to_string());
        }
    }
    if !blocks.is_empty() {
        return Ok(format!("{}\n", blocks.join("\n").trim_end_matches('\n')));
    }

    let Some(idx) = reply_text.find("diff --git ") else {
        return Ok(String::new());
    };
    let tail = &reply_text[idx..];
    let mut captured: Vec<&str> = Vec::new();
    let mut seen_hunk = false;
    let mut in_hunk = false;
    for line in split_lines_py(tail) {
        if diff_git_header_re().is_match(line) {
            captured.push(line);
            in_hunk = false;
            continue;
        }
        if hunk_re().is_match(line) {
            captured.push(line);
            seen_hunk = true;
            in_hunk = true;
            continue;
        }
        if in_hunk {
            let first = line.chars().next();
            if matches!(first, Some(' ' | '+' | '-' | '\\')) || line.is_empty() {
                captured.push(line);
                continue;
            }
            in_hunk = false;
        }
        if is_file_header_or_git_metadata(line) {
            captured.push(line);
            continue;
        }
        if seen_hunk {
            break;
        }
    }
    if captured.is_empty() {
        Ok(String::new())
    } else {
        Ok(format!("{}\n", captured.join("\n").trim_end_matches('\n')))
    }
}

fn is_file_header_or_git_metadata(line: &str) -> bool {
    line.starts_with("--- ")
        || line.starts_with("+++ ")
        || line.starts_with("index ")
        || line.starts_with("old mode ")
        || line.starts_with("new mode ")
        || line.starts_with("new file mode ")
        || line.starts_with("deleted file mode ")
        || line.starts_with("similarity index ")
        || line.starts_with("dissimilarity index ")
        || line.starts_with("rename from ")
        || line.starts_with("rename to ")
        || line.starts_with("copy from ")
        || line.starts_with("copy to ")
        || line.starts_with("Binary files ")
}

pub fn validate_unified_diff(diff_text: &str) -> Result<Vec<String>, ApplyError> {
    if diff_text.trim().is_empty() {
        return Err(ApplyError::new("Empty diff.", "apply-no-diff"));
    }
    let lines: Vec<&str> = split_lines_py(diff_text);
    let mut touched: Vec<String> = Vec::new();
    let mut seen_hunk_for_current = false;
    let mut in_file = false;
    let mut pending_paths: Vec<String> = Vec::new();
    let mut i = 0usize;
    let n = lines.len();
    while i < n {
        let line = lines[i];
        if let Some(caps) = diff_git_header_re().captures(line) {
            if in_file && !seen_hunk_for_current {
                // Previous file header had no hunk and was not a pure rename/mode block.
            }
            in_file = true;
            seen_hunk_for_current = false;
            for name in ["a", "b"] {
                let raw = caps.name(name).map(|m| m.as_str()).unwrap_or("");
                let p = raw.trim();
                if p == "/dev/null" {
                    continue;
                }
                reject_unsafe_path(p)?;
                pending_paths.push(p.to_string());
            }
            i += 1;
            continue;
        }
        if !in_file {
            i += 1;
            continue;
        }
        if line.starts_with("--- ") || line.starts_with("+++ ") {
            let ref_path = line[4..].trim();
            if ref_path != "/dev/null"
                && !(ref_path.starts_with("a/") || ref_path.starts_with("b/"))
            {
                return Err(ApplyError::new(
                    format!("Non a//b/ file header (absolute or bare path not allowed): {line}"),
                    "apply-bad-diff",
                ));
            }
            if ref_path != "/dev/null" {
                reject_unsafe_path(&ref_path[2..])?;
            }
            i += 1;
            continue;
        }
        if hunk_re().is_match(line) {
            seen_hunk_for_current = true;
            i += 1;
            while i < n {
                let bl = lines[i];
                if diff_git_header_re().is_match(bl) || hunk_re().is_match(bl) {
                    break;
                }
                let first = bl.chars().next();
                if !matches!(first, Some(' ' | '+' | '-' | '\\')) {
                    if bl.trim().is_empty() {
                        i += 1;
                        continue;
                    }
                    break;
                }
                if first == Some(' ') && elision_re().is_match(bl) {
                    return Err(ApplyError::new(
                        format!("Elided/abbreviated hunk content is not applyable: {bl:?}"),
                        "apply-bad-diff",
                    ));
                }
                i += 1;
            }
            for p in &pending_paths {
                if !touched.contains(p) {
                    touched.push(p.clone());
                }
            }
            pending_paths.clear();
            continue;
        }
        if is_allowed_file_metadata(line) {
            if line.starts_with("rename to ") || line.starts_with("copy to ") {
                let rel = line.splitn(3, ' ').nth(2).unwrap_or("").trim();
                reject_unsafe_path(rel)?;
            }
            for p in &pending_paths {
                if !touched.contains(p) {
                    touched.push(p.clone());
                }
            }
            i += 1;
            continue;
        }
        if !line.trim().is_empty() && !line.starts_with("\\ No newline") {
            return Err(ApplyError::new(
                format!(
                    "Unexpected non-diff line in patch (possible narrative/pseudo diff): {line:?}"
                ),
                "apply-bad-diff",
            ));
        }
        i += 1;
    }
    if touched.is_empty() {
        return Err(ApplyError::new(
            "Diff has no applyable hunks or rename/mode changes.",
            "apply-no-diff",
        ));
    }
    Ok(touched)
}

fn is_allowed_file_metadata(line: &str) -> bool {
    line.starts_with("rename ")
        || line.starts_with("copy ")
        || line.starts_with("old mode ")
        || line.starts_with("new mode ")
        || line.starts_with("new file mode ")
        || line.starts_with("deleted file mode ")
        || line.starts_with("index ")
        || line.starts_with("similarity index ")
        || line.starts_with("dissimilarity index ")
        || line.starts_with("Binary files ")
}

fn reject_unsafe_path(rel: &str) -> Result<(), ApplyError> {
    if !path_is_safe(rel, true) {
        let norm = rel.replace('\\', "/");
        if norm.is_empty() || norm.contains('\0') {
            return Err(ApplyError::new(
                format!("Empty/NUL path in diff: {rel:?}"),
                "apply-unsafe-path",
            ));
        }
        if norm.starts_with('/') || has_windows_drive_prefix(&norm) {
            return Err(ApplyError::new(
                format!("Absolute path not allowed in diff: {rel:?}"),
                "apply-unsafe-path",
            ));
        }
        if has_parent_component(&norm) {
            return Err(ApplyError::new(
                format!("Path traversal not allowed in diff: {rel:?}"),
                "apply-unsafe-path",
            ));
        }
        return Err(ApplyError::new(
            format!("Refusing diff touching VCS metadata: {rel:?}"),
            "apply-unsafe-path",
        ));
    }
    Ok(())
}

fn path_is_safe(rel: &str, reject_vcs: bool) -> bool {
    let norm = rel.replace('\\', "/");
    if norm.is_empty() || norm.contains('\0') {
        return false;
    }
    if norm.starts_with('/') || has_windows_drive_prefix(&norm) {
        return false;
    }
    let mut has_part = false;
    for component in Path::new(&norm).components() {
        match component {
            Component::Normal(part) => {
                has_part = true;
                if reject_vcs {
                    let lower = part.to_string_lossy().to_lowercase();
                    if lower == ".git" || lower == ".hg" || lower == ".svn" {
                        return false;
                    }
                }
            }
            Component::ParentDir => return false,
            Component::RootDir | Component::Prefix(_) => return false,
            Component::CurDir => {}
        }
    }
    has_part
}

fn has_windows_drive_prefix(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic()
}

fn has_parent_component(path: &str) -> bool {
    Path::new(path)
        .components()
        .any(|component| matches!(component, Component::ParentDir))
}

pub fn apply_patch(
    root: &Path,
    diff_text: &str,
    out_dir: &Path,
) -> Result<ApplyReport, ApplyError> {
    let applied_dir = owned_subdir(out_dir, "applied")?;
    let touched = validate_unified_diff(diff_text)?;
    let patch_path = applied_dir.join("implementation.patch");
    let patch_text = if diff_text.ends_with('\n') {
        diff_text.to_string()
    } else {
        format!("{diff_text}\n")
    };
    write_text(&patch_path, &patch_text, "apply-failed")?;

    require_clean_worktree(root)?;
    let head_before = git_head(root);

    // Base-drift gate (additive). If a build-context was recorded at submit time, verify the
    // worktree still matches the file versions Pro diffed against before touching anything. Absent
    // build-context (legacy / pre-format run) => skip and behave as today.
    if let Some(ctx) = load_build_context(out_dir) {
        base_drift_gate(root, diff_text, &ctx)?;
    }

    write_text(
        &applied_dir.join("pre-status.txt"),
        &run_git(root, ["status", "--short"]).stdout,
        "apply-failed",
    )?;

    let patch_arg = command_path(&patch_path);
    // Try a normal --check first; if it fails ONLY because the hunk headers miscount (the carrier
    // experiment's real chunk-1 failure mode), retry with --recount, which recomputes the @@ counts
    // from the hunk bodies. If --recount --check also fails, the patch genuinely does not apply.
    let check = run_git(
        root,
        [
            "apply",
            "--check",
            "--whitespace=nowarn",
            patch_arg.as_str(),
        ],
    );
    let use_recount = if check.status == 0 {
        false
    } else {
        let recount_check = run_git(
            root,
            [
                "apply",
                "--recount",
                "--check",
                "--whitespace=nowarn",
                patch_arg.as_str(),
            ],
        );
        if recount_check.status != 0 {
            return Err(ApplyError::new(
                format!(
                    "git apply --check failed (with and without --recount); patch does not apply cleanly to this worktree:\n{}",
                    non_empty_trimmed(&recount_check.stderr, &recount_check.stdout)
                ),
                "apply-check-failed",
            ));
        }
        true
    };
    let applied = if use_recount {
        run_git(
            root,
            [
                "apply",
                "--recount",
                "--whitespace=nowarn",
                patch_arg.as_str(),
            ],
        )
    } else {
        run_git(root, ["apply", "--whitespace=nowarn", patch_arg.as_str()])
    };
    if applied.status != 0 {
        rollback_to_clean(root);
        return Err(ApplyError::new(
            format!(
                "git apply failed after --check passed (rolled back):\n{}",
                non_empty_trimmed(&applied.stderr, &applied.stdout)
            ),
            "apply-failed",
        ));
    }

    let post_result = (|| -> Result<(), ApplyError> {
        let mut diff_text_out = run_git(root, ["diff", "--no-ext-diff", "--"]).stdout;
        let mut diff_stat_out = run_git(root, ["diff", "--stat", "--"]).stdout;
        for rel in &touched {
            if !git_path_tracked(root, rel) && root.join(rel).exists() {
                diff_text_out.push_str(&git_no_index_file_diff(root, rel, false));
                diff_stat_out.push_str(&git_no_index_file_diff(root, rel, true));
            }
        }
        write_text(
            &applied_dir.join("post-diff.patch"),
            &diff_text_out,
            "apply-failed",
        )?;
        write_text(
            &applied_dir.join("post-diff-stat.txt"),
            &diff_stat_out,
            "apply-failed",
        )?;
        write_text(
            &applied_dir.join("post-status.txt"),
            &run_git(root, ["status", "--short"]).stdout,
            "apply-failed",
        )?;
        write_text(
            &applied_dir.join("applied-files.txt"),
            &format!("{}\n", touched.join("\n")),
            "apply-failed",
        )?;
        Ok(())
    })();
    if let Err(err) = post_result {
        rollback_to_clean(root);
        return Err(ApplyError::new(
            format!(
                "Post-apply bookkeeping failed (rolled back): {}",
                err.message
            ),
            "apply-failed",
        ));
    }

    Ok(ApplyReport {
        ok: true,
        method: "patch".to_string(),
        worktree: root.display().to_string(),
        head_before,
        applied_files: touched,
        patch: patch_path.display().to_string(),
        post_diff: applied_dir.join("post-diff.patch").display().to_string(),
        post_diff_stat: applied_dir.join("post-diff-stat.txt").display().to_string(),
    })
}

fn command_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    #[cfg(windows)]
    {
        if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{rest}");
        }
        if let Some(rest) = raw.strip_prefix(r"\\?\") {
            return rest.to_string();
        }
    }
    raw.into_owned()
}

fn non_empty_trimmed<'a>(primary: &'a str, fallback: &'a str) -> String {
    let p = primary.trim();
    if !p.is_empty() {
        p.to_string()
    } else {
        fallback.trim().to_string()
    }
}

fn write_text(path: &Path, text: &str, kind: &'static str) -> Result<(), ApplyError> {
    fs::write(path, text).map_err(|err| ApplyError::new(err.to_string(), kind))
}

fn zip_member_path_safe(name: &str) -> bool {
    path_is_safe(name, true)
}

pub fn extract_zip(
    artifact: &Path,
    extract_dir: &Path,
) -> Result<Vec<ExtractedZipEntry>, ApplyError> {
    if extract_dir.exists() {
        let _ = if extract_dir.is_dir() {
            fs::remove_dir_all(extract_dir)
        } else {
            fs::remove_file(extract_dir)
        };
    }
    fs::create_dir_all(extract_dir)
        .map_err(|err| ApplyError::new(err.to_string(), "apply-unsafe-zip"))?;
    let root = fs::canonicalize(extract_dir)
        .map_err(|err| ApplyError::new(err.to_string(), "apply-unsafe-zip"))?;
    let file =
        File::open(artifact).map_err(|err| ApplyError::new(err.to_string(), "apply-unsafe-zip"))?;
    let mut zf = ZipArchive::new(file)
        .map_err(|err| ApplyError::new(err.to_string(), "apply-unsafe-zip"))?;
    let mut out = Vec::new();
    let mut total: u64 = 0;
    for idx in 0..zf.len() {
        let mut entry = zf
            .by_index(idx)
            .map_err(|err| ApplyError::new(err.to_string(), "apply-unsafe-zip"))?;
        let name = entry.name().replace('\\', "/");
        if entry.is_dir() {
            continue;
        }
        if entry
            .unix_mode()
            .map(|mode| (mode & 0o170000) == 0o120000)
            .unwrap_or(false)
        {
            return Err(ApplyError::new(
                format!("Refusing symlink member in zip: {name}"),
                "apply-unsafe-zip",
            ));
        }
        if !zip_member_path_safe(&name) {
            return Err(ApplyError::new(
                format!("Refusing unsafe member path in zip: {name}"),
                "apply-unsafe-zip",
            ));
        }
        total = total.saturating_add(entry.size());
        if total > ZIP_MAX_TOTAL {
            return Err(ApplyError::new(
                "Zip extracted size exceeds 200 MiB",
                "apply-zip-too-large",
            ));
        }
        let target = extract_dir.join(&name);
        let parent = target.parent().ok_or_else(|| {
            ApplyError::new(
                format!("Zip member escapes extract dir: {name}"),
                "apply-unsafe-zip",
            )
        })?;
        fs::create_dir_all(parent)
            .map_err(|err| ApplyError::new(err.to_string(), "apply-unsafe-zip"))?;
        let parent_resolved = fs::canonicalize(parent)
            .map_err(|err| ApplyError::new(err.to_string(), "apply-unsafe-zip"))?;
        if !parent_resolved.starts_with(&root) {
            return Err(ApplyError::new(
                format!("Zip member escapes extract dir: {name}"),
                "apply-unsafe-zip",
            ));
        }
        let file_name = target.file_name().ok_or_else(|| {
            ApplyError::new(
                format!("Zip member escapes extract dir: {name}"),
                "apply-unsafe-zip",
            )
        })?;
        let resolved_target = parent_resolved.join(file_name);
        if !resolved_target.starts_with(&root) {
            return Err(ApplyError::new(
                format!("Zip member escapes extract dir: {name}"),
                "apply-unsafe-zip",
            ));
        }
        let mut dst = File::create(&resolved_target)
            .map_err(|err| ApplyError::new(err.to_string(), "apply-unsafe-zip"))?;
        io::copy(&mut entry, &mut dst)
            .map_err(|err| ApplyError::new(err.to_string(), "apply-unsafe-zip"))?;
        out.push(ExtractedZipEntry {
            member: name,
            path: resolved_target.display().to_string(),
        });
    }
    Ok(out)
}

pub fn member_rel(member: &str, has_ws_prefix: bool) -> Option<String> {
    let mut parts = posix_parts(member);
    if parts.is_empty() {
        return None;
    }
    if has_ws_prefix {
        if parts[0] != WS_PREFIX {
            return None;
        }
        parts.remove(0);
    } else if parts[0] == ARTIFACT_PREFIX {
        return None;
    }
    if parts.is_empty() {
        return None;
    }
    let rel = parts.join("/");
    if zip_member_path_safe(&rel) {
        Some(rel)
    } else {
        None
    }
}

fn posix_parts(path: &str) -> Vec<String> {
    let norm = path.replace('\\', "/");
    Path::new(&norm)
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect()
}

pub fn sha256_file(path: &Path) -> Result<String, ApplyError> {
    let mut file =
        File::open(path).map_err(|err| ApplyError::new(err.to_string(), "apply-failed"))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 1 << 20];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|err| ApplyError::new(err.to_string(), "apply-failed"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn _sha256_file(path: &Path) -> Result<String, ApplyError> {
    sha256_file(path)
}

pub fn reconcile_zip_against_worktree(
    root: &Path,
    zip_path: &Path,
    applied_files: &[String],
    extract_dir: &Path,
) -> Result<ZipReconcileReport, ApplyError> {
    let extracted = extract_zip(zip_path, extract_dir)?;
    let has_ws = extracted.iter().any(|e| {
        let parts = posix_parts(&e.member);
        parts.first().map(|p| p == WS_PREFIX).unwrap_or(false)
    });
    let mut zip_rel: HashMap<String, PathBuf> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for e in &extracted {
        if let Some(rel) = member_rel(&e.member, has_ws) {
            if !zip_rel.contains_key(&rel) {
                order.push(rel.clone());
            }
            zip_rel.insert(rel, PathBuf::from(&e.path));
        }
    }
    let applied_set: HashSet<&str> = applied_files.iter().map(String::as_str).collect();
    let mut checked: Vec<String> = Vec::new();
    let mut mismatches: Vec<String> = Vec::new();
    for rel in &order {
        if !applied_set.contains(rel.as_str()) {
            continue;
        }
        let src = zip_rel.get(rel).expect("zip_rel order must contain key");
        let target = root.join(rel);
        if !target.exists() {
            mismatches.push(format!("{rel} (missing in worktree)"));
            continue;
        }
        let src_sha = sha256_file(src)?;
        let target_sha = sha256_file(&target)?;
        if src_sha != target_sha {
            mismatches.push(format!("{rel} (sha256 differs)"));
        } else {
            checked.push(rel.clone());
        }
    }
    if !mismatches.is_empty() {
        return Err(ApplyError::new(
            format!(
                "Zip content does not match the patched worktree (treat as manual apply): {}",
                mismatches.join(", ")
            ),
            "apply-zip-mismatch",
        ));
    }
    let mut zip_files: Vec<String> = zip_rel.keys().cloned().collect();
    zip_files.sort();
    Ok(ZipReconcileReport { checked, zip_files })
}

pub fn reconcile_sha_table(
    root: &Path,
    sha_table: &BTreeMap<String, String>,
    applied_files: &[String],
) -> Result<ShaReconcileReport, ApplyError> {
    let applied_set: HashSet<&str> = applied_files.iter().map(String::as_str).collect();
    let mut checked = Vec::new();
    let mut mismatches = Vec::new();
    for (rel, expected) in sha_table {
        if !applied_set.contains(rel.as_str()) {
            continue;
        }
        let target = root.join(rel);
        if !target.exists() {
            mismatches.push(format!("{rel} (missing in worktree)"));
            continue;
        }
        let actual = sha256_file(&target)?;
        if actual.to_lowercase() != expected.to_lowercase() {
            let actual_prefix = &actual[..actual.len().min(12)];
            let expected_prefix = &expected[..expected.len().min(12)];
            mismatches.push(format!(
                "{rel} (sha256 {actual_prefix} != {expected_prefix})"
            ));
        } else {
            checked.push(rel.clone());
        }
    }
    if !mismatches.is_empty() {
        return Err(ApplyError::new(
            format!(
                "Applied files do not match the inline sha256 table (treat as manual apply): {}",
                mismatches.join(", ")
            ),
            "apply-sha-mismatch",
        ));
    }
    Ok(ShaReconcileReport { checked })
}

pub fn parse_sha_table(reply_text: &str) -> BTreeMap<String, String> {
    let mut table = BTreeMap::new();
    for line in split_lines_py(reply_text) {
        if line.matches('|').count() >= 2 {
            let cells: Vec<&str> = line
                .trim()
                .trim_matches('|')
                .split('|')
                .map(str::trim)
                .collect();
            let sha = cells.iter().copied().find(|cell| sha_re().is_match(cell));
            let path = cells
                .iter()
                .copied()
                .find(|cell| table_path_re().is_match(cell) && !cell.contains(' '));
            if let (Some(sha), Some(path)) = (sha, path) {
                table.insert(normalize_sha_path(path), sha.to_lowercase());
            }
            continue;
        }
        if let Some(caps) = sha_row_re()
            .captures(line)
            .or_else(|| sha_row_re2().captures(line))
        {
            let path = caps.name("path").map(|m| m.as_str()).unwrap_or("");
            let sha = caps.name("sha").map(|m| m.as_str()).unwrap_or("");
            table.insert(normalize_sha_path(path), sha.to_lowercase());
        }
    }
    table
}

fn normalize_sha_path(path: &str) -> String {
    path.replace('\\', "/")
        .trim_start_matches(['.', '/'])
        .to_string()
}

pub fn owned_subdir(out_dir: &Path, name: &str) -> Result<PathBuf, ApplyError> {
    let out_dir = resolve_for_output(&expand_user(out_dir));
    let sub = out_dir.join(name);
    if fs::symlink_metadata(&sub)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(ApplyError::new(
            format!("Refusing symlinked output subdir: {}", sub.display()),
            "apply-unsafe-output-dir",
        ));
    }
    fs::create_dir_all(&sub).map_err(|err| ApplyError::new(err.to_string(), "apply-failed"))?;
    Ok(sub)
}

pub fn _owned_subdir(out_dir: &Path, name: &str) -> Result<PathBuf, ApplyError> {
    owned_subdir(out_dir, name)
}

fn expand_user(path: &Path) -> PathBuf {
    crate::home::expand_user(&path.to_string_lossy())
}

fn resolve_for_output(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn secure_git_command_preserves_windows_runtime_environment() {
        let command = secure_git_command(Path::new("."));
        let inherited = command
            .get_envs()
            .filter_map(|(name, value)| value.map(|value| (name.to_owned(), value.to_owned())))
            .collect::<HashMap<_, _>>();
        for name in [
            "SYSTEMROOT",
            "WINDIR",
            "TEMP",
            "TMP",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
        ] {
            if let Some(expected) = env::var_os(name) {
                assert_eq!(inherited.get(std::ffi::OsStr::new(name)), Some(&expected));
            }
        }
    }
}
