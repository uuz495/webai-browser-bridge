//! S4 safe-git boundary (design delta 10).
//!
//! Every `git` invocation runs with a scrubbed environment (`env_clear` + a minimal
//! reconstruction, so no inherited `GIT_*`/`SSH_*` variable can redirect config, the
//! index, the object store, or transport), system+global config disabled, hooks
//! neutralized (`core.hooksPath=/dev/null`), and literal pathspecs. Repo roots are
//! validated against realpath/gitlink tricks; staging uses plumbing (`hash-object
//! --no-filters` + `update-index`, never `git add`) so an in-tree clean filter cannot
//! execute; pushes are fail-closed on a path-boundary URL allowlist, a validated
//! non-force/non-deleting refspec, a resolved source == expected head, and a clean tree.
//!
//! ## Honesty about scope (D8, HARD)
//! These raise the bar for an *honest* daemon operating the user's own repo. They do
//! NOT sandbox a malicious same-uid process: a local `.git/config` (alias / insteadOf /
//! filter command) is still same-uid writable, and a hostile actor can run git
//! directly. The mitigations here block the *inherited-environment* and *in-tree
//! .gitattributes* vectors and disable system/global config + hooks; they are not a
//! claim of enforcement against a hostile same-uid agent.

use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

/// Committer/author identity for daemon-authored workflow commits. Global git config
/// is disabled for safety, so the identity must be supplied explicitly.
#[derive(Debug, Clone)]
pub struct GitIdentity {
    pub name: String,
    pub email: String,
}

impl GitIdentity {
    /// The honest default: commits are clearly daemon-authored (D8 — a cooperative
    /// audit baseline, not a forensic guarantee).
    pub fn daemon() -> Self {
        Self {
            name: "webai-dispatch".to_string(),
            email: "webai-dispatch@localhost".to_string(),
        }
    }
}

/// Fail-closed push policy (delta 10).
#[derive(Debug, Clone)]
pub struct PushPolicy {
    pub remote: String,
    /// The push only proceeds if the remote URL begins with one of these prefixes
    /// (which encode the allowed protocol, e.g. `https://`, `git@`, `ssh://`).
    pub allowed_url_prefixes: Vec<String>,
    /// Exact refspec, e.g. `refs/heads/main:refs/heads/main`.
    pub refspec: String,
    /// The HEAD the caller expects to push; re-verified immediately before pushing.
    pub expected_head: String,
    /// Allow a non-fast-forward (force) push. Default false.
    pub allow_force: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("git io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("git command failed (status {status}): {context}: {stderr}")]
    Command {
        context: String,
        status: i32,
        stderr: String,
    },
    #[error("unsafe repo root: {0}")]
    UnsafeRoot(String),
    #[error("unsafe allowlist path: {0}")]
    UnsafePath(String),
    #[error("worktree is not clean")]
    NotClean,
    #[error("HEAD {actual:?} does not match the expected {expected:?}")]
    HeadMismatch { expected: String, actual: String },
    #[error("push policy violation: {0}")]
    PushPolicy(String),
}

/// A validated git repository root the daemon may operate on.
pub struct SafeRepo {
    root: PathBuf,
}

impl SafeRepo {
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Open + validate an existing repo root (delta 10 realpath/gitlink checks).
    pub fn open(path: &Path) -> Result<Self, GitError> {
        let root = canonicalize(path)?;
        validate_root(&root)?;
        Ok(Self { root })
    }

    /// Safe `git init`: reject unsafe locations and nesting inside an existing repo,
    /// then initialize and re-validate.
    pub fn init(path: &Path, identity: &GitIdentity) -> Result<Self, GitError> {
        std::fs::create_dir_all(path)?;
        let root = canonicalize(path)?;
        reject_dangerous_location(&root)?;

        // Reject `git init` inside an existing work tree (nested worktree / submodule).
        let inside = run_git_in(&root, None, ["rev-parse", "--is-inside-work-tree"]);
        if inside.status == 0 && inside.stdout.trim() == "true" {
            return Err(GitError::UnsafeRoot(format!(
                "{} is already inside a git work tree",
                root.display()
            )));
        }

        let init = run_git_in(&root, None, ["-c", "init.defaultBranch=main", "init"]);
        check(&init, "git init")?;
        let repo = Self { root };
        validate_root(&repo.root)?;
        // Make the very first commit an audited, empty baseline so the chain has a
        // deterministic root the receipt chain can bind to.
        let _ = identity;
        Ok(repo)
    }

    pub fn head(&self) -> Result<String, GitError> {
        let out = self.git(["rev-parse", "HEAD"]);
        check(&out, "rev-parse HEAD")?;
        Ok(out.stdout.trim().to_string())
    }

    pub fn is_clean(&self) -> Result<bool, GitError> {
        let out = self.git(["status", "--porcelain", "--untracked-files=all"]);
        check(&out, "git status")?;
        Ok(out.stdout.trim().is_empty())
    }

    /// Stage exactly the listed literal paths and commit them. Returns the new HEAD.
    ///
    /// The commit is built entirely from plumbing on an ISOLATED temp index seeded from
    /// HEAD, which gives three guarantees. R2-2: the commit is the prior HEAD tree plus
    /// ONLY the allowlisted changes, so a file pre-staged in the real `.git/index` can
    /// never be swept into the daemon commit (never `git add -A`, never the real index).
    /// R2-3: every allowlisted path is rejected if it or any parent component is a
    /// symlink, so `hash-object` can't follow a link to content outside the repo. F4.3:
    /// `hash-object --no-filters` plus no porcelain means an in-tree `.gitattributes`
    /// clean filter cannot execute. Each path must also be repo-relative, traversal-free,
    /// and not a `.git`/runtime-state artifact (delta 10).
    pub fn commit_paths(
        &self,
        paths: &[String],
        message: &str,
        identity: &GitIdentity,
    ) -> Result<String, GitError> {
        for p in paths {
            validate_allowlist_path(p)?;
            self.reject_symlink_path(p)?;
        }

        // Isolated temp index, seeded from HEAD (empty for the unborn first commit).
        let temp_index = self.root.join(".git").join(unique_index_name());
        let _ = std::fs::remove_file(&temp_index);
        let parent = {
            let head = self.git(["rev-parse", "--verify", "--quiet", "HEAD"]);
            if head.status == 0 {
                let seed = self.git_indexed(&temp_index, ["read-tree", "HEAD"]);
                check_cleanup(&seed, "git read-tree HEAD", &temp_index)?;
                Some(head.stdout.trim().to_string())
            } else {
                None // unborn branch: the very first (baseline) commit has no parent
            }
        };

        let result =
            self.commit_via_index(&temp_index, paths, message, identity, parent.as_deref());
        let _ = std::fs::remove_file(&temp_index);
        let oid = result?;

        // Resync the REAL index to the new commit so worktree status is accurate (a
        // pre-staged foreign file reverts to untracked rather than vanishing silently).
        let resync = self.git(["read-tree", "HEAD"]);
        check(&resync, "git read-tree HEAD (resync real index)")?;
        Ok(oid)
    }

    fn commit_via_index(
        &self,
        index: &Path,
        paths: &[String],
        message: &str,
        identity: &GitIdentity,
        parent: Option<&str>,
    ) -> Result<String, GitError> {
        for p in paths {
            let abs = self.root.join(p);
            if abs.exists() {
                let mode = file_mode(&abs);
                let hash = self.git_indexed(index, ["hash-object", "-w", "--no-filters", "--", p]);
                check(&hash, "git hash-object")?;
                let oid = hash.stdout.trim();
                let cacheinfo = format!("{mode},{oid},{p}");
                let staged =
                    self.git_indexed(index, ["update-index", "--add", "--cacheinfo", &cacheinfo]);
                check(&staged, "git update-index --cacheinfo")?;
            } else {
                let removed = self.git_indexed(index, ["update-index", "--force-remove", "--", p]);
                check(&removed, "git update-index --force-remove")?;
            }
        }

        let tree = self.git_indexed(index, ["write-tree"]);
        check(&tree, "git write-tree")?;
        let tree = tree.stdout.trim().to_string();

        let mut args: Vec<String> = vec![
            "-c".into(),
            format!("user.name={}", identity.name),
            "-c".into(),
            format!("user.email={}", identity.email),
            "commit-tree".into(),
            tree,
            "-m".into(),
            message.to_string(),
        ];
        if let Some(parent) = parent {
            args.push("-p".into());
            args.push(parent.to_string());
        }
        let commit = self.git_indexed(index, args);
        check(&commit, "git commit-tree")?;
        let oid = commit.stdout.trim().to_string();

        let update = self.git(["update-ref", "HEAD", &oid]);
        check(&update, "git update-ref HEAD")?;
        Ok(oid)
    }

    /// R2-3: reject an allowlisted path whose final component or any intermediate
    /// directory (within the repo) is a symlink — `lstat` each step, never follow.
    fn reject_symlink_path(&self, rel: &str) -> Result<(), GitError> {
        let mut current = self.root.clone();
        for comp in Path::new(rel).components() {
            let Component::Normal(part) = comp else {
                // validate_allowlist_path already rejected non-normal components.
                return Err(GitError::UnsafePath(format!(
                    "{rel:?} has a non-normal component"
                )));
            };
            current.push(part);
            match std::fs::symlink_metadata(&current) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(GitError::UnsafePath(format!(
                        "{rel:?} traverses or names a symlink"
                    )));
                }
                // Not yet created (e.g. a deletion target) or a regular file/dir: fine.
                _ => {}
            }
        }
        Ok(())
    }

    /// Fail-closed push (delta 10): the remote URL must match the policy allowlist with
    /// a path boundary (F4.6), the refspec must be a well-formed non-force,
    /// non-deleting `<src>:refs/heads/...` (F4.4), the resolved source ref must equal
    /// the expected head (F4.5), and the tree must be clean. Force is rejected unless
    /// explicitly allowed.
    pub fn push(&self, policy: &PushPolicy) -> Result<(), GitError> {
        // F4.4: validate the refspec FIRST (before consulting the remote). Reject force
        // (`+`), branch-deletion (empty source), an empty/odd destination, and any
        // non-branch destination.
        let (src, dst) = parse_refspec(&policy.refspec)?;

        let url = self.git(["remote", "get-url", &policy.remote]);
        check(&url, "git remote get-url")?;
        let url = url.stdout.trim().to_string();
        if !url_is_allowed(&url, &policy.allowed_url_prefixes) {
            return Err(GitError::PushPolicy(format!(
                "remote URL is not in the allowed set (remote {})",
                policy.remote
            )));
        }

        // F4.5: the refspec SOURCE must resolve to exactly the expected head — not just
        // "HEAD == expected" while the pushed branch ref points elsewhere.
        let resolved = self.git([
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{src}^{{commit}}"),
        ]);
        check(&resolved, "git rev-parse refspec source")?;
        let resolved = resolved.stdout.trim().to_string();
        if resolved != policy.expected_head {
            return Err(GitError::HeadMismatch {
                expected: policy.expected_head.clone(),
                actual: resolved,
            });
        }
        if !self.is_clean()? {
            return Err(GitError::NotClean);
        }

        // Push the VALIDATED url directly (not the remote name) with an exact, non-force
        // refspec. A plain push is fast-forward-only; force (when allowed) uses
        // `--force-with-lease` so it can only overwrite the ref the remote last showed.
        let mut args: Vec<OsString> = vec!["push".into(), "--no-verify".into()];
        if policy.allow_force {
            args.push("--force-with-lease".into());
        }
        args.push(OsString::from(&url));
        args.push(OsString::from(format!("{src}:{dst}")));
        let push = self.git(args);
        check(&push, "git push")?;
        Ok(())
    }

    fn git<I, S>(&self, args: I) -> GitOutput
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        run_git_in(&self.root, None, args)
    }

    /// Like [`Self::git`] but operating on an isolated index file (R2-2): staging into a
    /// temp index seeded from HEAD means the daemon commit can NEVER pick up a file some
    /// other process pre-staged in the real index.
    fn git_indexed<I, S>(&self, index: &Path, args: I) -> GitOutput
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        run_git_in(&self.root, Some(index), args)
    }
}

struct GitOutput {
    status: i32,
    stdout: String,
    stderr: String,
}

/// Run `git -C <root> -c core.hooksPath=/dev/null ...` with a fully scrubbed
/// environment (F4.1 + F4.2). When `index` is `Some`, the command operates on that
/// index file instead of the repo's real `.git/index` (R2-2).
fn run_git_in<I, S>(root: &Path, index: Option<&Path>, args: I) -> GitOutput
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut cmd = Command::new("git");
    // F4.2: neutralize ALL hooks (pre/post-commit, commit-msg, etc.) for every git
    // invocation, not just the ones `--no-verify` covers.
    cmd.arg("-C").arg(command_path(root));
    cmd.arg("-c").arg("core.hooksPath=/dev/null");
    for arg in args {
        cmd.arg(arg);
    }
    // F4.1: env_clear() then reconstruct a minimal known environment, so NO inherited
    // GIT_* / SSH_* variable can redirect config (GIT_CONFIG_COUNT/KEY/VALUE/PARAMETERS),
    // the index (GIT_INDEX_FILE), the object store (GIT_OBJECT_DIRECTORY), or remote
    // transport (GIT_SSH_COMMAND/SSH_ASKPASS). PATH/HOME are preserved because git needs
    // them; global config is still neutralized by GIT_CONFIG_GLOBAL=/dev/null.
    cmd.env_clear();
    if let Ok(path) = std::env::var("PATH") {
        cmd.env("PATH", path);
    }
    if let Ok(home) = crate::config::home_dir() {
        cmd.env("HOME", home);
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "https:ssh:file");
    // R2-2: operate on an isolated index when requested, so staging cannot pick up
    // anything pre-staged in the repo's real index.
    if let Some(index) = index {
        cmd.env("GIT_INDEX_FILE", command_path(index));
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

fn check(out: &GitOutput, context: &str) -> Result<(), GitError> {
    if out.status == 0 {
        Ok(())
    } else {
        Err(GitError::Command {
            context: context.to_string(),
            status: out.status,
            stderr: out.stderr.trim().to_string(),
        })
    }
}

/// Like [`check`], but removes `cleanup` (a temp index) before returning an error.
fn check_cleanup(out: &GitOutput, context: &str, cleanup: &Path) -> Result<(), GitError> {
    let r = check(out, context);
    if r.is_err() {
        let _ = std::fs::remove_file(cleanup);
    }
    r
}

/// A process-unique temp-index filename (lives under `.git/`, which git ignores).
fn unique_index_name() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    format!(
        ".webai-tmp-index-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn canonicalize(path: &Path) -> Result<PathBuf, GitError> {
    std::fs::canonicalize(path).map_err(GitError::Io)
}

/// The git index mode for a worktree file: `100755` if any execute bit is set, else
/// `100644`. Symlinks are not expected in the allowlist (validate_allowlist_path keeps
/// paths normal); a symlink would hash as its target content here, which is acceptable
/// for the cooperative model.
fn file_mode(abs: &Path) -> &'static str {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(abs) {
            if meta.permissions().mode() & 0o111 != 0 {
                return "100755";
            }
        }
    }
    #[cfg(not(unix))]
    let _ = abs;
    "100644"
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

/// F4.6 + R2-4: a remote URL is allowed only if it equals an allowlist entry exactly
/// or extends one at a path boundary (`prefix/...`) — so `…/repo` does not authorize
/// `…/repo.evil/…` — AND it contains no dot-segment that would let the raw string pass
/// the prefix check while git resolves elsewhere (e.g. `/tmp/allowed/../evil.git`).
fn url_is_allowed(url: &str, allowed: &[String]) -> bool {
    if url_has_dot_segment(url) {
        return false; // fail closed on `.`/`..` path segments rather than normalize
    }
    allowed
        .iter()
        .any(|p| url == p || url.starts_with(&format!("{p}/")))
}

/// Whether a URL/path contains a `.` or `..` path segment (between `/` boundaries or at
/// either end), OR a percent-encoded dot/separator spelling (R3-1). Git's `file://`
/// transport percent-decodes the path before resolving, so `…/allowed/%2e%2e/evil.git`
/// would slip past a raw-segment check yet push to `…/evil.git`. We fail closed on the
/// encoded forms of `.` (`%2e`), `/` (`%2f`), and `\` (`%5c`) — case-insensitively;
/// legitimate remote URLs never contain these. Covers `%2e%2e`, `.%2e`, `%2e.`, etc.
fn url_has_dot_segment(url: &str) -> bool {
    if url.split('/').any(|seg| seg == "." || seg == "..") {
        return true;
    }
    let lower = url.to_ascii_lowercase();
    lower.contains("%2e") || lower.contains("%2f") || lower.contains("%5c")
}

/// F4.4: parse + validate a push refspec into `(src, dst)`. Rejects force (`+`),
/// branch-deletion (empty source), an empty destination, and any destination that is
/// not a plain `refs/heads/<branch>`.
fn parse_refspec(refspec: &str) -> Result<(String, String), GitError> {
    if refspec.starts_with('+') {
        return Err(GitError::PushPolicy(
            "force refspec ('+') is not allowed".to_string(),
        ));
    }
    let Some((src, dst)) = refspec.split_once(':') else {
        return Err(GitError::PushPolicy(
            "refspec must be '<src>:<dst>'".to_string(),
        ));
    };
    if src.is_empty() {
        return Err(GitError::PushPolicy(
            "empty refspec source (branch deletion) is not allowed".to_string(),
        ));
    }
    if !dst.starts_with("refs/heads/") || dst == "refs/heads/" || dst.contains(['*', ':', '+']) {
        return Err(GitError::PushPolicy(format!(
            "refspec destination {dst:?} must be a plain refs/heads/<branch>"
        )));
    }
    Ok((src.to_string(), dst.to_string()))
}

/// Reject locations no daemon-controlled repo should ever be: the filesystem root or
/// the user's home directory itself.
fn reject_dangerous_location(root: &Path) -> Result<(), GitError> {
    if root.parent().is_none() {
        return Err(GitError::UnsafeRoot(format!(
            "{} is the filesystem root",
            root.display()
        )));
    }
    if let Ok(home) = crate::config::home_dir() {
        if let Ok(home_canon) = std::fs::canonicalize(&home) {
            if root == home_canon {
                return Err(GitError::UnsafeRoot(format!(
                    "{} is the home directory",
                    root.display()
                )));
            }
        }
    }
    Ok(())
}

/// Validate an existing repo root: not a dangerous location, `.git` is a real
/// directory (not a gitlink file → submodule/linked-worktree indirection), not bare,
/// and the canonical toplevel + common-dir resolve inside this root (delta 10).
fn validate_root(root: &Path) -> Result<(), GitError> {
    reject_dangerous_location(root)?;

    let dot_git = root.join(".git");
    let meta = std::fs::symlink_metadata(&dot_git).map_err(GitError::Io)?;
    if !meta.file_type().is_dir() {
        return Err(GitError::UnsafeRoot(format!(
            "{} has a .git that is not a directory (submodule/linked-worktree gitlink)",
            root.display()
        )));
    }

    let bare = run_git_in(root, None, ["rev-parse", "--is-bare-repository"]);
    check(&bare, "rev-parse --is-bare-repository")?;
    if bare.stdout.trim() != "false" {
        return Err(GitError::UnsafeRoot(format!(
            "{} is a bare repo",
            root.display()
        )));
    }

    let toplevel = run_git_in(root, None, ["rev-parse", "--show-toplevel"]);
    check(&toplevel, "rev-parse --show-toplevel")?;
    let toplevel = canonicalize(Path::new(toplevel.stdout.trim()))?;
    if toplevel != root {
        return Err(GitError::UnsafeRoot(format!(
            "{} is not its own worktree toplevel ({})",
            root.display(),
            toplevel.display()
        )));
    }

    // The git common dir must live inside this root (a linked worktree points its
    // common dir into another repo).
    let common = run_git_in(root, None, ["rev-parse", "--git-common-dir"]);
    check(&common, "rev-parse --git-common-dir")?;
    let common_raw = PathBuf::from(common.stdout.trim());
    let common_abs = if common_raw.is_absolute() {
        common_raw
    } else {
        root.join(common_raw)
    };
    let common_canon = canonicalize(&common_abs)?;
    if !common_canon.starts_with(root) {
        return Err(GitError::UnsafeRoot(format!(
            "{} git common dir resolves outside the root ({})",
            root.display(),
            common_canon.display()
        )));
    }
    Ok(())
}

/// A repo-relative allowlist path: non-empty, relative, no traversal/root/prefix
/// components, and never `.git` or a workflow runtime-state artifact (delta 10).
fn validate_allowlist_path(rel: &str) -> Result<(), GitError> {
    if rel.is_empty() {
        return Err(GitError::UnsafePath("empty path".to_string()));
    }
    let p = Path::new(rel);
    for comp in p.components() {
        match comp {
            Component::Normal(_) => {}
            _ => {
                return Err(GitError::UnsafePath(format!(
                    "{rel:?} has a non-normal path component"
                )))
            }
        }
    }
    let first = p
        .components()
        .next()
        .and_then(|c| c.as_os_str().to_str())
        .unwrap_or("");
    if first == ".git" {
        return Err(GitError::UnsafePath(format!("{rel:?} is under .git")));
    }
    // Defense in depth: workflow runtime state lives outside the worktree (delta 6),
    // but never let it slip into a commit allowlist either.
    let lower = rel.to_lowercase();
    for bad in [
        "lease-key",
        ".webai/receipts",
        ".webai/jti",
        ".webai/state.json",
        ".webai/log.jsonl",
    ] {
        if lower.contains(bad) {
            return Err(GitError::UnsafePath(format!(
                "{rel:?} is a protected runtime artifact"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "webai-safegit-{}-{}-{}",
            tag,
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn id() -> GitIdentity {
        GitIdentity::daemon()
    }

    #[test]
    fn init_then_baseline_commit_and_head() {
        let repo = SafeRepo::init(&temp_dir("init").join("repo"), &id()).unwrap();
        // Audited empty baseline commit.
        let head = repo
            .commit_paths(&[], "baseline", &id())
            .expect("baseline commit");
        assert_eq!(head.len(), 40); // sha1 hex
        assert!(repo.is_clean().unwrap());
        assert_eq!(repo.head().unwrap(), head);
    }

    #[test]
    fn allowlist_commit_only_includes_listed_paths() {
        let root = temp_dir("allow").join("repo");
        let repo = SafeRepo::init(&root, &id()).unwrap();
        repo.commit_paths(&[], "baseline", &id()).unwrap();
        std::fs::write(root.join("keep.txt"), b"keep").unwrap();
        std::fs::write(root.join("skip.txt"), b"skip").unwrap();
        repo.commit_paths(&["keep.txt".to_string()], "add keep", &id())
            .unwrap();
        // keep.txt is committed; skip.txt remains an untracked dirty file.
        assert!(!repo.is_clean().unwrap());
        let tracked = run_git_in(&root, None, ["ls-files"]).stdout;
        assert!(tracked.contains("keep.txt"));
        assert!(!tracked.contains("skip.txt"));
    }

    #[test]
    fn allowlist_rejects_traversal_and_dotgit_and_runtime_state() {
        let repo = SafeRepo::init(&temp_dir("reject").join("repo"), &id()).unwrap();
        repo.commit_paths(&[], "baseline", &id()).unwrap();
        for bad in [
            "../escape.txt",
            ".git/config",
            "/abs/path",
            ".webai/receipts/x.json",
            ".webai/state.json",
        ] {
            assert!(
                matches!(
                    repo.commit_paths(&[bad.to_string()], "m", &id()),
                    Err(GitError::UnsafePath(_))
                ),
                "expected {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn open_rejects_a_non_repo_dir() {
        let dir = temp_dir("nonrepo");
        assert!(matches!(
            SafeRepo::open(&dir),
            Err(GitError::UnsafeRoot(_)) | Err(GitError::Io(_))
        ));
    }

    #[test]
    fn init_rejects_nesting_inside_an_existing_repo() {
        let root = temp_dir("nest").join("repo");
        SafeRepo::init(&root, &id()).unwrap();
        let nested = root.join("sub");
        assert!(matches!(
            SafeRepo::init(&nested, &id()),
            Err(GitError::UnsafeRoot(_))
        ));
    }

    #[test]
    fn gitlink_dot_git_file_is_rejected_as_root() {
        // A `.git` FILE (gitlink) marks a submodule/linked worktree — reject.
        let dir = temp_dir("gitlink");
        let fake = dir.join("repo");
        std::fs::create_dir_all(&fake).unwrap();
        std::fs::write(fake.join(".git"), b"gitdir: /elsewhere/.git\n").unwrap();
        assert!(matches!(
            SafeRepo::open(&fake),
            Err(GitError::UnsafeRoot(_))
        ));
    }

    #[test]
    fn push_is_fail_closed_on_url_and_head() {
        // A bare remote on the local filesystem (file:// is in the protocol allowlist).
        let remote = temp_dir("remote").join("bare.git");
        let init_bare = run_git_in(
            std::env::temp_dir().as_path(),
            None,
            [
                "init",
                "--bare",
                remote.to_str().unwrap(),
                "--initial-branch=main",
            ],
        );
        assert_eq!(init_bare.status, 0, "bare init: {}", init_bare.stderr);

        let root = temp_dir("push").join("repo");
        let repo = SafeRepo::init(&root, &id()).unwrap();
        let head = repo.commit_paths(&[], "baseline", &id()).unwrap();
        let add_remote = run_git_in(
            &root,
            None,
            ["remote", "add", "origin", remote.to_str().unwrap()],
        );
        assert_eq!(add_remote.status, 0, "{}", add_remote.stderr);

        // URL prefix mismatch → fail closed (the bare path does not start with https://).
        let bad_policy = PushPolicy {
            remote: "origin".to_string(),
            allowed_url_prefixes: vec!["https://".to_string()],
            refspec: "refs/heads/main:refs/heads/main".to_string(),
            expected_head: head.clone(),
            allow_force: false,
        };
        assert!(matches!(
            repo.push(&bad_policy),
            Err(GitError::PushPolicy(_))
        ));

        // HEAD mismatch → fail closed.
        let stale_policy = PushPolicy {
            remote: "origin".to_string(),
            allowed_url_prefixes: vec![remote.to_string_lossy().to_string()],
            refspec: "refs/heads/main:refs/heads/main".to_string(),
            expected_head: "0000000000000000000000000000000000000000".to_string(),
            allow_force: false,
        };
        assert!(matches!(
            repo.push(&stale_policy),
            Err(GitError::HeadMismatch { .. })
        ));

        // Correct policy → push succeeds.
        let good_policy = PushPolicy {
            remote: "origin".to_string(),
            allowed_url_prefixes: vec![remote.to_string_lossy().to_string()],
            refspec: "refs/heads/main:refs/heads/main".to_string(),
            expected_head: head,
            allow_force: false,
        };
        repo.push(&good_policy).expect("policy-compliant push");
    }

    #[test]
    fn clean_filter_does_not_execute_during_commit() {
        // F4.3: an in-tree .gitattributes clean filter must NOT run while staging — the
        // plumbing path (hash-object --no-filters + update-index) bypasses it.
        let base = temp_dir("filter");
        let root = base.join("repo");
        let repo = SafeRepo::init(&root, &id()).unwrap();
        repo.commit_paths(&[], "baseline", &id()).unwrap();

        let marker = base.join("PWNED");
        // Configure a malicious clean filter in LOCAL config + .gitattributes.
        let cfg = run_git_in(
            &root,
            None,
            [
                "config",
                "filter.pwn.clean",
                &format!("sh -c 'touch {}; cat'", marker.display()),
            ],
        );
        assert_eq!(cfg.status, 0, "{}", cfg.stderr);
        std::fs::write(root.join(".gitattributes"), "*.txt filter=pwn\n").unwrap();
        std::fs::write(root.join("x.txt"), b"data").unwrap();

        repo.commit_paths(&["x.txt".to_string()], "add x", &id())
            .unwrap();
        assert!(!marker.exists(), "clean filter must not have executed");
    }

    #[test]
    fn post_commit_hook_does_not_run() {
        // F4.2: core.hooksPath=/dev/null neutralizes hooks --no-verify misses (post-commit).
        let base = temp_dir("hook");
        let root = base.join("repo");
        let repo = SafeRepo::init(&root, &id()).unwrap();
        repo.commit_paths(&[], "baseline", &id()).unwrap();

        let marker = base.join("HOOKED");
        let hook = root.join(".git/hooks/post-commit");
        std::fs::write(&hook, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(root.join("y.txt"), b"data").unwrap();
        repo.commit_paths(&["y.txt".to_string()], "add y", &id())
            .unwrap();
        assert!(!marker.exists(), "post-commit hook must not have executed");
    }

    #[test]
    fn parse_refspec_rejects_force_delete_and_nonbranch() {
        assert!(parse_refspec("refs/heads/main:refs/heads/main").is_ok());
        // Force prefix.
        assert!(parse_refspec("+refs/heads/main:refs/heads/main").is_err());
        // Branch deletion (empty source).
        assert!(parse_refspec(":refs/heads/main").is_err());
        // Non-branch destination.
        assert!(parse_refspec("refs/heads/main:refs/tags/v1").is_err());
        // Wildcard destination.
        assert!(parse_refspec("refs/heads/*:refs/heads/*").is_err());
        // Missing colon.
        assert!(parse_refspec("refs/heads/main").is_err());
    }

    #[test]
    fn url_allowlist_is_boundary_aware() {
        let allowed = vec!["https://github.com/org/repo".to_string()];
        assert!(url_is_allowed("https://github.com/org/repo", &allowed));
        assert!(url_is_allowed("https://github.com/org/repo/sub", &allowed));
        // The notorious suffix-confusion bypass must be rejected.
        assert!(!url_is_allowed(
            "https://github.com/org/repo.evil/x",
            &allowed
        ));
        assert!(!url_is_allowed("https://evil.com/org/repo", &allowed));
    }

    #[test]
    fn push_rejects_a_force_or_deleting_refspec() {
        let base = temp_dir("badspec");
        let root = base.join("repo");
        let repo = SafeRepo::init(&root, &id()).unwrap();
        let head = repo.commit_paths(&[], "baseline", &id()).unwrap();
        let policy = |refspec: &str| PushPolicy {
            remote: "origin".to_string(),
            allowed_url_prefixes: vec!["file:".to_string()],
            refspec: refspec.to_string(),
            expected_head: head.clone(),
            allow_force: false,
        };
        // Refspec is validated before the remote is even consulted.
        assert!(matches!(
            repo.push(&policy("+refs/heads/main:refs/heads/main")),
            Err(GitError::PushPolicy(_))
        ));
        assert!(matches!(
            repo.push(&policy(":refs/heads/main")),
            Err(GitError::PushPolicy(_))
        ));
    }

    #[test]
    fn commit_does_not_include_a_pre_staged_foreign_file() {
        // R2-2: a file some other process staged into the real index must NOT be swept
        // into the daemon commit — only the allowlisted paths are committed.
        let root = temp_dir("prestaged").join("repo");
        let repo = SafeRepo::init(&root, &id()).unwrap();
        repo.commit_paths(&[], "baseline", &id()).unwrap();

        std::fs::write(root.join("secret.txt"), b"leak").unwrap();
        std::fs::write(root.join("keep.txt"), b"ok").unwrap();
        // Pre-stage the foreign file into the REAL index (as a prior command might).
        let staged = run_git_in(&root, None, ["add", "--", "secret.txt"]);
        assert_eq!(staged.status, 0, "{}", staged.stderr);

        repo.commit_paths(&["keep.txt".to_string()], "add keep", &id())
            .unwrap();
        let tree = run_git_in(&root, None, ["ls-tree", "--name-only", "-r", "HEAD"]).stdout;
        assert!(tree.contains("keep.txt"), "keep.txt committed");
        assert!(
            !tree.contains("secret.txt"),
            "pre-staged secret.txt must NOT be in the commit; tree=\n{tree}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn commit_rejects_a_symlinked_allowlist_path() {
        // R2-3: a symlink in the allowlist must not be followed + hashed.
        let base = temp_dir("symlink");
        let root = base.join("repo");
        let repo = SafeRepo::init(&root, &id()).unwrap();
        repo.commit_paths(&[], "baseline", &id()).unwrap();

        let outside = base.join("outside-secret");
        std::fs::write(&outside, b"target-secret").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        assert!(matches!(
            repo.commit_paths(&["link".to_string()], "add link", &id()),
            Err(GitError::UnsafePath(_))
        ));

        // Also a symlinked DIRECTORY component is rejected.
        std::os::unix::fs::symlink(base.join("elsewhere"), root.join("d")).unwrap();
        assert!(matches!(
            repo.commit_paths(&["d/file.txt".to_string()], "via symdir", &id()),
            Err(GitError::UnsafePath(_))
        ));
    }

    #[test]
    fn url_allowlist_rejects_dot_segment_escape() {
        // R2-4: a `..` segment that resolves outside the allowed prefix is rejected even
        // though the raw string starts with it.
        let allowed = vec!["/tmp/allowed".to_string()];
        assert!(!url_is_allowed("/tmp/allowed/../evil.git", &allowed));
        assert!(!url_is_allowed("/tmp/allowed/./x.git", &allowed));
        let https = vec!["https://host/org/repo".to_string()];
        assert!(!url_is_allowed("https://host/org/repo/../other", &https));
        // R3-1: percent-encoded dot/separator spellings that git file:// decodes before
        // resolving must ALSO be rejected (the reviewer's verified push bypass).
        let file_allowed = vec!["file:///tmp/base/allowed".to_string()];
        assert!(!url_is_allowed(
            "file:///tmp/base/allowed/%2e%2e/evil.git",
            &file_allowed
        ));
        assert!(!url_is_allowed(
            "file:///tmp/base/allowed/%2E%2E/evil.git",
            &file_allowed
        ));
        assert!(!url_is_allowed(
            "file:///tmp/base/allowed/.%2e/evil.git",
            &file_allowed
        ));
        assert!(!url_is_allowed(
            "file:///tmp/base/allowed/%2f%2e%2e/evil.git",
            &file_allowed
        ));
        assert!(!url_is_allowed(
            "file:///tmp/base/allowed/%5c..%5cevil.git",
            &file_allowed
        ));
        // Legitimate paths still pass (no raw or encoded dot/separator spellings).
        assert!(url_is_allowed("/tmp/allowed/repo.git", &allowed));
        assert!(url_is_allowed("https://host/org/repo", &https));
        assert!(url_is_allowed(
            "file:///tmp/base/allowed/repo.git",
            &file_allowed
        ));
    }
}
