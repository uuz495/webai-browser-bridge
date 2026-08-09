use crate::apply::{
    apply_patch, extract_diffs_from_reply, git_head, git_root, parse_sha_table,
    reconcile_sha_table, reconcile_zip_against_worktree, require_clean_worktree, rollback_to_clean,
    run_git, secure_git_command, sha256_file, write_build_context, ApplyError, BuildContext,
    GitOutput, WorktreeLock,
};
use crate::attach::{
    build_overview_archive, collect_attachments, collect_handoff_attachments, MAX_ATTACH_BYTES,
};
use crate::brief::{
    build_brief, build_gdrive_prefetch_brief, build_github_brief,
    build_github_gdrive_handoff_brief, build_github_gdrive_push_brief, build_github_prefetch_brief,
    build_overview_brief, build_review_brief, ReviewBaseline,
};
use crate::creds;
use crate::disclosure::write_disclosure;
use crate::http::{
    poll_result, resolve_base_url, submit_with_options, terminal_result_error, HelperError,
    SubmitOptions,
};
use gate::auth::wire::CONNECTOR_INTERMEDIATE_AUDIENCE;
use gate::lease::TaskCapability;
use gate::{pack_archive_with_content_policy, ArchiveContentPolicy, PackRequest};
use serde::Deserialize;
use serde_json::{json, Value};
use std::env;
use std::fs;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Mode {
    #[default]
    Implement,
    Review,
    Overview,
}

impl Mode {
    fn is_overview(self) -> bool {
        self == Self::Overview
    }

    // Capability predicates — explicit per-behaviour queries that replace the old
    // binary is_review at every behavioural site, so Overview (text-output,
    // no-apply) cannot accidentally inherit implement semantics. The remaining
    // capability predicates (requires_worktree / accepts_validation /
    // allows_resume_apply) are wired with the --attach-dir / overview brief work
    // in S3-c2/c3.
    fn applies_patch(self) -> bool {
        matches!(self, Self::Implement)
    }

    fn uses_git_snapshot(self, temporary: bool, has_worktree: bool) -> bool {
        !temporary && has_worktree && matches!(self, Self::Implement | Self::Review)
    }

    fn is_text_output(self) -> bool {
        matches!(self, Self::Review | Self::Overview)
    }

    fn intent(self) -> &'static str {
        match self {
            Self::Implement => "implement",
            Self::Review => "review",
            Self::Overview => "overview",
        }
    }
}

#[derive(Debug, Default, Clone)]
struct Args {
    task: Option<String>,
    mode: Mode,
    worktree: Option<String>,
    attach: Vec<String>,
    attach_profile: Option<String>,
    // S3-c3: pack a whole directory into ONE gate-built archive (the overview / 512 MB
    // path) instead of the per-file attachment loop. v1 = exactly one root.
    attach_dir: Vec<String>,
    exclude: Vec<String>,
    context: Vec<String>,
    validation: Vec<String>,
    out_dir: Option<String>,
    base_url: Option<String>,
    token: Option<String>,
    timeout_minutes: f64,
    lock_timeout_seconds: f64,
    no_apply: bool,
    tmp: bool,
    dry_run: bool,
    resume: Option<String>,
    apply_only: bool,
    force_new: bool,
    allow_secret_like_prompt: bool,
    // S6 enforce mode (default OFF on the daemon): a workflow-aware orchestrator pre-mints a BOUND
    // lease + the matching task id and passes them here; the helper forwards them verbatim instead
    // of self-minting a context-free placeholder. Both unset on the cooperative path.
    workflow_lease: Option<String>,
    workflow_task_id: Option<String>,
    auto_workflow: Option<bool>,
    github_gdrive: bool,
    gdrive_ref: Vec<String>,
}

impl Args {
    fn new() -> Self {
        Self {
            timeout_minutes: 160.0,
            ..Self::default()
        }
    }
}

#[derive(Debug)]
enum RunError {
    Helper(HelperError),
    Apply(ApplyError),
}

impl From<HelperError> for RunError {
    fn from(err: HelperError) -> Self {
        Self::Helper(err)
    }
}

impl From<ApplyError> for RunError {
    fn from(err: ApplyError) -> Self {
        Self::Apply(err)
    }
}

impl From<std::io::Error> for RunError {
    fn from(err: std::io::Error) -> Self {
        Self::Helper(HelperError::from(err))
    }
}

impl From<serde_json::Error> for RunError {
    fn from(err: serde_json::Error) -> Self {
        Self::Helper(HelperError::from(err))
    }
}

pub fn main(argv: Vec<String>) -> i32 {
    if argv.first().map(String::as_str) == Some("self-install") {
        return crate::install::run_self_install(&argv[1..]);
    }
    if argv.len() == 1 && matches!(argv[0].as_str(), "-h" | "--help") {
        println!("{}", usage());
        return 0;
    }

    let args = match parse_args(argv) {
        Ok(args) => args,
        Err(err) => {
            emit(&json!({
                "status": "error",
                "error_kind": err.kind,
                "error_message": err.message,
            }));
            return 2;
        }
    };

    let token = args.token.clone().filter(|s| !s.is_empty()).or_else(|| {
        env::var("WEBAI_DISPATCH_TOKEN")
            .ok()
            .filter(|s| !s.is_empty())
    });
    let base_url = resolve_base_url(args.base_url.as_deref());

    let out_dir = if let Some(resume) = &args.resume {
        let out_dir = absolute_path(expand_user(resume));
        if !out_dir.is_dir() {
            emit(&json!({
                "status": "error",
                "error_kind": "resume-missing",
                "error_message": format!("no such run dir: {}", out_dir.display()),
            }));
            return 2;
        }
        out_dir
    } else {
        // NOTE: do NOT derive the default run directory from the raw task text — it is
        // unverified, pre-secret-scan input and would leak a credential-shaped first line into
        // the path + emitted summaries. default_out_dir is content-independent.
        let out_dir = args
            .out_dir
            .as_ref()
            .map(|p| absolute_path(expand_user(p)))
            .unwrap_or_else(default_out_dir);
        if let Err(err) = fs::create_dir_all(&out_dir) {
            emit(&json!({
                "status": "error",
                "error_kind": "helper-error",
                "error_message": err.to_string(),
                "out_dir": out_dir.display().to_string(),
            }));
            return 2;
        }
        out_dir
    };

    let worktree = args
        .worktree
        .as_ref()
        .map(|p| absolute_path(expand_user(p)));

    if args.resume.is_some() {
        if let Some(summary) = read_json(&out_dir.join("final-summary.json")) {
            if completed_summary_is_valid(&summary) {
                let validations_ok = summary
                    .get("validations")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .all(|item| item.get("ok").and_then(Value::as_bool).unwrap_or(false))
                    })
                    .unwrap_or(true);
                emit(&summary);
                return if validations_ok { 0 } else { 4 };
            }
        }
    }

    if !args.no_apply
        && !args.apply_only
        && args.resume.is_none()
        && worktree.is_none()
        && !args.dry_run
    {
        emit(&json!({
            "status": "error",
            "error_kind": "bad-args",
            "error_message": "--worktree required unless --no-apply",
        }));
        return 2;
    }

    match run_lifecycle(args, token, base_url, out_dir.clone(), worktree) {
        Ok(code) => code,
        Err(err) => {
            let (kind, message) = match err {
                RunError::Helper(err) => (err.kind, err.message),
                RunError::Apply(err) => (err.kind, err.message),
            };
            let summary = json!({
                "status": "error",
                "error_kind": kind,
                "error_message": message,
                "out_dir": out_dir.display().to_string(),
            });
            let _ = write_json(&out_dir.join("final-summary.json"), &summary);
            emit(&summary);
            2
        }
    }
}

const TASK_CAPABILITY_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const CONNECTOR_INTERMEDIATE_CAPABILITY_TTL: Duration = Duration::from_secs(5 * 60);
const GITHUB_ORG_ENV: &str = "WEBAI_GITHUB_ORG";
const GITHUB_ARCHIVE_NAME: &str = "git-tracked-project.zip";

fn signing_key_once<'a>(
    loaded: &mut bool,
    signing_key: &'a mut Option<Vec<u8>>,
) -> Result<Option<&'a [u8]>, HelperError> {
    if !*loaded {
        *signing_key = creds::signing_key()?;
        *loaded = true;
    }
    Ok(signing_key.as_deref())
}

fn task_capability_from_value(value: &Value) -> Option<String> {
    value
        .get("capability")
        .and_then(Value::as_str)
        .filter(|capability| !capability.is_empty())
        .map(str::to_string)
}

fn string_array(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

fn github_handoff_flag(submitted: &Value, field: &str) -> bool {
    submitted
        .get("github")
        .and_then(|github| github.get(field))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn persisted_followup(submitted: &Value, field: &str) -> Option<(String, Option<String>)> {
    let value = submitted.get(field)?;
    let task_id = value.get("task_id").and_then(value_to_task_id)?;
    if task_id.is_empty() {
        return None;
    }
    let capability = value
        .get("capability")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    Some((task_id, capability))
}

fn fallback_task_capability(signing_key: &[u8], task_id: &str) -> String {
    TaskCapability::mint(signing_key, task_id, TASK_CAPABILITY_TTL)
}

fn mint_connector_intermediate_capability(
    loaded: &mut bool,
    signing_key: &mut Option<Vec<u8>>,
) -> Result<String, HelperError> {
    let key = signing_key_once(loaded, signing_key)?.ok_or_else(|| {
        HelperError::new(
            "connector intermediate work requires the daemon signing key",
            "connector-intermediate-capability-missing",
        )
    })?;
    Ok(TaskCapability::mint(
        key,
        CONNECTOR_INTERMEDIATE_AUDIENCE,
        CONNECTOR_INTERMEDIATE_CAPABILITY_TTL,
    ))
}

fn write_submitted_json(path: &Path, value: &Value) -> Result<(), HelperError> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(&bytes)?;
    #[cfg(unix)]
    {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct GithubHandoff {
    archive: Option<PathBuf>,
    archive_bytes: u64,
    branch: String,
    head: String,
    remote_ref: String,
    remote_head: Option<String>,
    remote_url: Option<String>,
    web_url: Option<String>,
    owner: Option<String>,
    push: Value,
}

#[derive(Debug)]
struct GithubPublication {
    remote_ref: String,
    remote_head: String,
    report: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GithubDestination {
    name_with_owner: String,
    remote_url: String,
    web_url: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GithubRepoMetadata {
    name_with_owner: String,
    visibility: String,
    url: String,
}

fn review_baseline_from_handoff(handoff: &GithubHandoff) -> ReviewBaseline {
    let publication = if handoff.push.get("created_repo").and_then(Value::as_bool) == Some(true) {
        format!(
            "Because origin was absent, the helper created the configured private repository under the {} owner, explicitly pushed this captured commit to {}, and verified that ref at the same SHA before dispatch.",
            handoff.owner.as_deref().unwrap_or("configured GitHub"),
            handoff.remote_ref
        )
    } else if handoff.push.get("skipped").and_then(Value::as_bool) == Some(true) {
        "This is a dry-run, so the helper recorded the required publication step without performing another push."
            .to_string()
    } else {
        format!(
            "Before dispatch, the helper explicitly pushed this captured commit to {} and verified that the remote ref resolved to the exact same SHA.",
            handoff.remote_ref
        )
    };
    ReviewBaseline {
        repository: handoff
            .web_url
            .clone()
            .or_else(|| handoff.remote_url.clone())
            .unwrap_or_else(|| "(origin remote URL unavailable)".to_string()),
        branch: handoff.branch.clone(),
        head: handoff.head.clone(),
        publication,
    }
}

fn prepare_github_handoff(
    worktree: Option<&Path>,
    out_dir: &Path,
    dry_run: bool,
    allow_connector_prefetch: bool,
    lock_timeout_seconds: f64,
) -> Result<Option<GithubHandoff>, RunError> {
    let Some(worktree) = worktree else {
        return Ok(None);
    };
    let root = git_root(worktree)?;
    let _lock = WorktreeLock::new(&root, lock_timeout_seconds, 0.5)?;
    require_clean_worktree(&root)?;
    fs::create_dir_all(out_dir)?;
    let branch = current_branch(&root)?;
    let head = git_head(&root).ok_or_else(|| {
        HelperError::new(
            "git HEAD is unavailable; commit the repository before using GitHub handoff mode",
            "github-head-missing",
        )
    })?;
    let remote_ref = format!("refs/heads/{branch}");
    let archive = out_dir.join(GITHUB_ARCHIVE_NAME);
    build_git_archive(&root, &archive, &head)?;

    let publication = if dry_run {
        None
    } else {
        Some(ensure_github_remote_and_push(&root, &branch, &head)?)
    };
    verify_git_baseline_unchanged(&root, &branch, &head)?;

    let remote_url = git_remote_url(&root).ok();
    let web_url = remote_url.as_deref().and_then(github_web_url);
    let owner = remote_url
        .as_deref()
        .and_then(github_name_with_owner)
        .and_then(|identity| identity.split_once('/').map(|(owner, _)| owner.to_string()))
        .or_else(|| configured_github_org().ok());
    let archive_bytes = fs::metadata(&archive)?.len();
    let archive = if allow_connector_prefetch {
        fs::remove_file(&archive)?;
        None
    } else if archive_bytes > MAX_ATTACH_BYTES {
        return Err(HelperError::new(
            format!(
                "git-tracked project archive is {archive_bytes} bytes, above the ChatGPT direct-upload ceiling of {MAX_ATTACH_BYTES}; rerun with --github-gdrive so Thinking can prepare the pushed GitHub baseline in the shared sandbox",
            ),
            "github-archive-too-large",
        )
        .into());
    } else {
        Some(archive)
    };
    Ok(Some(GithubHandoff {
        archive,
        archive_bytes,
        branch,
        head,
        remote_ref: publication
            .as_ref()
            .map(|value| value.remote_ref.clone())
            .unwrap_or(remote_ref),
        remote_head: publication.as_ref().map(|value| value.remote_head.clone()),
        remote_url,
        web_url,
        owner,
        push: publication
            .map(|value| value.report)
            .unwrap_or_else(|| json!({"ok": null, "skipped": true, "reason": "dry-run"})),
    }))
}

fn ensure_github_remote_and_push(
    root: &Path,
    branch: &str,
    head: &str,
) -> Result<GithubPublication, HelperError> {
    reject_unsafe_local_git_transport_config(root)?;
    let created_repo = if local_git_config_values(root, "remote.origin.url")?.is_empty() {
        create_origin_repo(root)?;
        true
    } else {
        false
    };

    // Destination identity is a publication boundary, not presentation metadata. Validate the
    // existing/new origin and GitHub's authoritative visibility before a single source byte is
    // pushed. An unrelated preconfigured origin must never inherit handoff publication rights.
    let destination = validate_github_destination(root)?;

    push_captured_sha(root, branch, head, created_repo, &destination)
}

fn push_captured_sha(
    root: &Path,
    branch: &str,
    head: &str,
    created_repo: bool,
    destination: &GithubDestination,
) -> Result<GithubPublication, HelperError> {
    let transport = IsolatedGitTransport::from_local_branch(root, branch, head, "publish")?;
    let remote_ref = format!("refs/heads/{branch}");
    let refspec = format!("{head}:{remote_ref}");
    let push = run_github_git(
        transport.repository(),
        &destination.remote_url,
        [
            "push",
            "--no-verify",
            destination.remote_url.as_str(),
            refspec.as_str(),
        ],
    );
    if !push.success() {
        return Err(HelperError::new(
            format!(
                "git push of captured baseline {head} to origin/{branch} failed: {}",
                git_output_tail(&push)
            ),
            "github-push-failed",
        ));
    }
    let remote_head = remote_branch_sha(transport.repository(), &destination.remote_url, branch)?;
    if remote_head != head {
        return Err(HelperError::new(
            format!(
                "the validated GitHub URL's {branch} branch resolved to {remote_head} after push, expected captured baseline {head}"
            ),
            "github-push-unverified",
        ));
    }
    Ok(GithubPublication {
        remote_ref: remote_ref.clone(),
        remote_head: remote_head.clone(),
        report: json!({
            "ok": true,
            "created_repo": created_repo,
            "org": destination.name_with_owner.split('/').next().unwrap_or(""),
            "repository": destination.name_with_owner,
            "visibility": "PRIVATE",
            "remote": destination.remote_url,
            "web_url": destination.web_url,
            "branch": branch,
            "remote_ref": remote_ref,
            "pushed_head": head,
            "remote_head": remote_head,
            "command": format!("git push --no-verify <validated-url> {refspec}"),
            "output_tail": git_output_tail(&push),
        }),
    })
}

struct IsolatedGitTransport {
    root: PathBuf,
    repository: PathBuf,
}

fn normalize_windows_git_local_path(raw: &str) -> String {
    let normalized = raw.replace('\\', "/");
    if let Some(rest) = normalized.strip_prefix("//?/UNC/") {
        format!("//{rest}")
    } else if let Some(rest) = normalized.strip_prefix("//?/") {
        rest.to_string()
    } else {
        normalized
    }
}

fn local_git_fetch_source(source: &Path) -> String {
    let raw = source.to_string_lossy();
    if cfg!(windows) {
        normalize_windows_git_local_path(&raw)
    } else {
        raw.into_owned()
    }
}

const GH_HTTPS_CREDENTIAL_HELPER: &str =
    "credential.https://github.com.helper=!gh auth git-credential";

fn github_https_credential_allowed(remote: &str) -> bool {
    remote.starts_with("https://github.com/") && github_name_with_owner(remote).is_some()
}

fn github_git_command(root: &Path, remote: &str) -> Command {
    let mut command = secure_git_command(root);
    if github_https_credential_allowed(remote) {
        command
            .arg("-c")
            .arg("credential.https://github.com.helper=")
            .arg("-c")
            .arg(GH_HTTPS_CREDENTIAL_HELPER);
    }
    command
}

fn run_github_git<I, S>(root: &Path, remote: &str, args: I) -> GitOutput
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let mut command = github_git_command(root, remote);
    command.args(args);
    match command.output() {
        Ok(output) => GitOutput {
            status: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        },
        Err(error) => GitOutput {
            status: -1,
            stdout: String::new(),
            stderr: error.to_string(),
        },
    }
}

impl IsolatedGitTransport {
    fn from_local_branch(
        source: &Path,
        branch: &str,
        expected_head: &str,
        purpose: &str,
    ) -> Result<Self, HelperError> {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_else(|_| Duration::from_secs(0))
            .as_nanos();
        let root = env::temp_dir().join(format!(
            "webai-git-transport-{purpose}-{}-{nonce}",
            std::process::id()
        ));
        #[cfg(unix)]
        let mut builder = fs::DirBuilder::new();
        #[cfg(not(unix))]
        let builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        builder.create(&root).map_err(|err| {
            HelperError::new(
                format!("could not create private Git transport directory: {err}"),
                "github-transport-init-failed",
            )
        })?;
        let repository = root.join("transport.git");
        let init = secure_git_command(&root)
            .args(["init", "--bare"])
            .arg(&repository)
            .output()
            .map_err(|err| {
                HelperError::new(
                    format!("could not initialize isolated Git transport: {err}"),
                    "github-transport-init-failed",
                )
            })?;
        if !init.status.success() {
            let _ = fs::remove_dir_all(&root);
            return Err(HelperError::new(
                format!(
                    "could not initialize isolated Git transport: {}",
                    String::from_utf8_lossy(&init.stderr).trim()
                ),
                "github-transport-init-failed",
            ));
        }
        let transport = Self { root, repository };

        let source_ref = format!("refs/heads/{branch}");
        let isolated_ref = "refs/webai/source";
        let refspec = format!("{source_ref}:{isolated_ref}");
        let fetch_source = local_git_fetch_source(source);
        let fetch = run_git(
            transport.repository(),
            [
                "fetch",
                "--no-tags",
                "--no-write-fetch-head",
                fetch_source.as_str(),
                refspec.as_str(),
            ],
        );
        if !fetch.success() {
            return Err(HelperError::new(
                format!(
                    "could not import captured Git baseline into isolated transport: {}",
                    git_output_tail(&fetch)
                ),
                "github-transport-import-failed",
            ));
        }
        let imported = run_git(
            transport.repository(),
            ["rev-parse", "--verify", "refs/webai/source^{commit}"],
        );
        if !imported.success() || imported.stdout.trim() != expected_head {
            return Err(HelperError::new(
                "isolated Git transport did not import the exact captured baseline",
                "github-transport-import-failed",
            ));
        }
        Ok(transport)
    }

    fn repository(&self) -> &Path {
        &self.repository
    }

    fn materialize_candidate(&self, commit: &str) -> Result<PathBuf, HelperError> {
        let candidate = self.root.join("candidate");
        let add = run_git(
            &self.repository,
            [
                "worktree",
                "add",
                "--detach",
                candidate.to_string_lossy().as_ref(),
                commit,
            ],
        );
        if !add.success() {
            return Err(HelperError::new(
                format!(
                    "could not materialize isolated Git result: {}",
                    git_output_tail(&add)
                ),
                "github-candidate-invalid",
            ));
        }
        let status = run_git(
            &candidate,
            ["status", "--porcelain", "--untracked-files=all"],
        );
        if !status.success()
            || !status.stdout.trim().is_empty()
            || git_head(&candidate).as_deref() != Some(commit)
        {
            return Err(HelperError::new(
                "isolated Git result did not materialize as the exact clean remote commit",
                "github-candidate-invalid",
            ));
        }
        Ok(candidate)
    }

    fn bundle_ref(&self, reference: &str) -> Result<PathBuf, HelperError> {
        let bundle = self.root.join("verified-result.bundle");
        let create = run_git(
            &self.repository,
            [
                "bundle",
                "create",
                bundle.to_string_lossy().as_ref(),
                reference,
            ],
        );
        if !create.success() {
            return Err(HelperError::new(
                format!(
                    "could not package isolated Git result: {}",
                    git_output_tail(&create)
                ),
                "github-candidate-invalid",
            ));
        }
        Ok(bundle)
    }
}

impl Drop for IsolatedGitTransport {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn validate_github_destination(root: &Path) -> Result<GithubDestination, HelperError> {
    let remote_url = validated_origin_transport(root, None)?;
    let expected = github_name_with_owner(&remote_url).ok_or_else(|| {
        HelperError::new(
            "refusing to publish captured source: origin is not an exact github.com repository URL",
            "github-origin-invalid",
        )
    })?;

    let output = Command::new("gh")
        .args([
            "repo",
            "view",
            &expected,
            "--json",
            "nameWithOwner,visibility,url",
        ])
        .output()
        .map_err(|err| {
            HelperError::new(
                format!("failed to query GitHub repository metadata for {expected}: {err}"),
                "github-metadata-failed",
            )
        })?;
    if !output.status.success() {
        return Err(HelperError::new(
            format!(
                "gh repo view {expected} failed before publication: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
            "github-metadata-failed",
        ));
    }
    let metadata = serde_json::from_slice::<GithubRepoMetadata>(&output.stdout).map_err(|err| {
        HelperError::new(
            format!("invalid GitHub repository metadata for {expected}: {err}"),
            "github-metadata-invalid",
        )
    })?;
    validate_github_metadata(&expected, &remote_url, metadata)
}

fn validate_github_metadata(
    expected: &str,
    remote_url: &str,
    metadata: GithubRepoMetadata,
) -> Result<GithubDestination, HelperError> {
    if metadata.name_with_owner != expected {
        return Err(HelperError::new(
            format!(
                "GitHub metadata identifies {}, expected {expected}",
                metadata.name_with_owner
            ),
            "github-repository-mismatch",
        ));
    }
    if metadata.visibility != "PRIVATE" {
        return Err(HelperError::new(
            format!(
                "refusing to publish captured source: {expected} visibility is {}, expected PRIVATE",
                metadata.visibility
            ),
            "github-visibility-invalid",
        ));
    }
    let metadata_identity = github_name_with_owner(&metadata.url).ok_or_else(|| {
        HelperError::new(
            format!("GitHub metadata returned a non-github.com URL for {expected}"),
            "github-metadata-invalid",
        )
    })?;
    if metadata_identity != expected {
        return Err(HelperError::new(
            format!("GitHub metadata URL identifies {metadata_identity}, expected {expected}"),
            "github-repository-mismatch",
        ));
    }
    Ok(GithubDestination {
        name_with_owner: expected.to_string(),
        remote_url: remote_url.to_string(),
        web_url: metadata.url.trim_end_matches(".git").to_string(),
    })
}

fn configured_github_org() -> Result<String, HelperError> {
    let org = env::var(GITHUB_ORG_ENV).unwrap_or_default();
    let org = org.trim();
    let valid = !org.is_empty()
        && org.len() <= 39
        && !org.starts_with('-')
        && !org.ends_with('-')
        && org
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-');
    if !valid {
        return Err(HelperError::new(
            format!("set {GITHUB_ORG_ENV} to a valid GitHub owner before creating a repository"),
            "github-org-required",
        ));
    }
    Ok(org.to_string())
}

fn create_origin_repo(root: &Path) -> Result<(), HelperError> {
    let repo = repo_name_from_root(root)?;
    let org = configured_github_org()?;
    let full = format!("{org}/{repo}");
    let output = Command::new("gh")
        .args(["repo", "create", &full, "--private", "--source"])
        .arg(root)
        .args(["--remote", "origin"])
        .output()
        .map_err(|err| {
            HelperError::new(
                format!("failed to run gh for GitHub repo creation: {err}"),
                "github-create-failed",
            )
        })?;
    if !output.status.success() {
        return Err(HelperError::new(
            format!(
                "gh repo create {full} failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
            "github-create-failed",
        ));
    }
    Ok(())
}

fn local_git_config_values(root: &Path, key: &str) -> Result<Vec<String>, HelperError> {
    let output = run_git(root, ["config", "--local", "--get-all", key]);
    if output.status == 1 && output.stdout.trim().is_empty() {
        return Ok(Vec::new());
    }
    if !output.success() {
        return Err(HelperError::new(
            format!(
                "could not inspect local Git configuration key {key}: {}",
                git_output_tail(&output)
            ),
            "github-git-config-invalid",
        ));
    }
    Ok(output
        .stdout
        .lines()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect())
}

fn reject_unsafe_local_git_transport_config(root: &Path) -> Result<(), HelperError> {
    let names = run_git(root, ["config", "--local", "--name-only", "--list"]);
    if !names.success() {
        return Err(HelperError::new(
            format!(
                "could not inspect repository-local Git configuration: {}",
                git_output_tail(&names)
            ),
            "github-git-config-invalid",
        ));
    }
    let rejected = names.stdout.lines().find(|name| {
        let name = name.trim().to_ascii_lowercase();
        name == "remote.origin.pushurl"
            || (name.starts_with("url.")
                && (name.ends_with(".insteadof") || name.ends_with(".pushinsteadof")))
            || name == "include.path"
            || (name.starts_with("includeif.") && name.ends_with(".path"))
    });
    if let Some(name) = rejected {
        return Err(HelperError::new(
            format!(
                "refusing GitHub handoff because repository-local Git transport configuration contains {name}"
            ),
            "github-git-config-invalid",
        ));
    }
    Ok(())
}

fn validated_origin_transport(root: &Path, expected: Option<&str>) -> Result<String, HelperError> {
    reject_unsafe_local_git_transport_config(root)?;
    let urls = local_git_config_values(root, "remote.origin.url")?;
    if urls.len() != 1 {
        return Err(HelperError::new(
            format!(
                "origin must contain exactly one fetch URL and no push URL; observed {} fetch URLs",
                urls.len()
            ),
            if urls.is_empty() {
                "github-origin-missing"
            } else {
                "github-origin-invalid"
            },
        ));
    }
    if !local_git_config_values(root, "remote.origin.pushurl")?.is_empty() {
        return Err(HelperError::new(
            "origin pushurl is not allowed; GitHub handoff uses one validated immutable transport URL",
            "github-origin-invalid",
        ));
    }
    let url = urls.into_iter().next().expect("exactly one URL");
    if expected.is_some_and(|expected| url != expected) {
        return Err(HelperError::new(
            format!(
                "origin changed after submit; expected {}, found {url}",
                expected.unwrap_or_default()
            ),
            "github-origin-mismatch",
        ));
    }
    Ok(url)
}

fn repo_name_from_root(root: &Path) -> Result<String, HelperError> {
    let raw = root
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("webai-project");
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            out.push(ch);
        } else {
            out.push('-');
        }
    }
    let out = out.trim_matches(['.', '-']).to_string();
    if out.is_empty() {
        Err(HelperError::new(
            "could not derive a GitHub repository name from the worktree path",
            "github-create-failed",
        ))
    } else {
        Ok(out)
    }
}

#[derive(Debug)]
struct GitTreeMember {
    path: String,
    #[cfg_attr(windows, allow(dead_code))]
    mode: String,
    object_id: String,
}

struct MaterializedGitTree {
    root: PathBuf,
}

impl MaterializedGitTree {
    fn create(archive: &Path) -> Result<Self, HelperError> {
        let parent = archive.parent().unwrap_or_else(|| Path::new("."));
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_else(|_| Duration::from_secs(0))
            .as_nanos();
        let root = parent.join(format!(".webai-git-tree-{}-{nonce}", std::process::id()));
        #[cfg(unix)]
        let mut builder = fs::DirBuilder::new();
        #[cfg(not(unix))]
        let builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        builder.create(&root).map_err(|err| {
            HelperError::new(
                format!(
                    "could not create private Git snapshot staging directory {}: {err}",
                    root.display()
                ),
                "github-archive-failed",
            )
        })?;
        Ok(Self { root })
    }
}

impl Drop for MaterializedGitTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub(crate) fn build_git_archive(
    root: &Path,
    archive: &Path,
    head: &str,
) -> Result<(), HelperError> {
    let members = git_tree_members(root, head)?;
    let materialized = MaterializedGitTree::create(archive)?;
    for member in &members {
        materialize_git_blob(root, &materialized.root, member)?;
    }

    pack_archive_with_content_policy(
        PackRequest {
            root: materialized.root.clone(),
            members: members.into_iter().map(|member| member.path).collect(),
            out_path: archive.to_path_buf(),
        },
        ArchiveContentPolicy::Preserve,
    )
    .map(|_| ())
    .map_err(|err| {
        HelperError::new(
            format!("Gate could not build canonical Git snapshot: {err}"),
            "github-archive-invalid",
        )
    })
}

fn git_tree_members(root: &Path, head: &str) -> Result<Vec<GitTreeMember>, HelperError> {
    let output = secure_git_command(root)
        .args(["ls-tree", "-rz", "--full-tree"])
        .arg(head)
        .output()
        .map_err(|err| {
            HelperError::new(
                format!("could not run git ls-tree for {head}: {err}"),
                "github-archive-failed",
            )
        })?;
    if !output.status.success() {
        return Err(HelperError::new(
            format!(
                "could not enumerate tracked files for {head}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
            "github-archive-failed",
        ));
    }

    let mut members = Vec::new();
    for record in output.stdout.split(|byte| *byte == 0) {
        if record.is_empty() {
            continue;
        }
        let tab = record
            .iter()
            .position(|byte| *byte == b'\t')
            .ok_or_else(|| {
                HelperError::new(
                    "git ls-tree returned an invalid record",
                    "github-archive-invalid",
                )
            })?;
        let metadata = std::str::from_utf8(&record[..tab]).map_err(|_| {
            HelperError::new(
                "Git commit contains malformed tree metadata",
                "github-archive-invalid",
            )
        })?;
        let path = std::str::from_utf8(&record[tab + 1..]).map_err(|_| {
            HelperError::new(
                "Git commit contains a non-UTF-8 tracked path",
                "github-archive-invalid",
            )
        })?;
        let mut fields = metadata.split_whitespace();
        let mode = fields.next().unwrap_or_default();
        let object_type = fields.next().unwrap_or_default();
        let object_id = fields.next().unwrap_or_default();
        if fields.next().is_some()
            || object_type != "blob"
            || !matches!(mode, "100644" | "100755")
            || !valid_git_object_id(object_id)
            || validated_git_path(path).is_err()
        {
            return Err(HelperError::new(
                "Git commit contains a non-regular or malformed tracked entry",
                "github-archive-invalid",
            ));
        }
        members.push(GitTreeMember {
            path: path.to_string(),
            mode: mode.to_string(),
            object_id: object_id.to_string(),
        });
    }
    if members.is_empty() {
        return Err(HelperError::new(
            "Git commit contains no regular tracked files",
            "github-archive-invalid",
        ));
    }
    Ok(members)
}

fn valid_git_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn validated_git_path(path: &str) -> Result<PathBuf, HelperError> {
    let candidate = Path::new(path);
    if path.is_empty()
        || candidate.is_absolute()
        || candidate
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(HelperError::new(
            format!("Git commit contains an unsafe tracked path: {path:?}"),
            "github-archive-invalid",
        ));
    }
    Ok(candidate.to_path_buf())
}

fn materialize_git_blob(
    repository: &Path,
    destination_root: &Path,
    member: &GitTreeMember,
) -> Result<(), HelperError> {
    let relative = validated_git_path(&member.path)?;
    let destination = destination_root.join(&relative);
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(if member.mode == "100755" {
        0o700
    } else {
        0o600
    });
    let mut file = options.open(&destination)?;

    let mut child = secure_git_command(repository)
        .args(["cat-file", "blob"])
        .arg(&member.object_id)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| {
            HelperError::new(
                format!("could not read Git blob {}: {err}", member.object_id),
                "github-archive-failed",
            )
        })?;
    let copy_result = child
        .stdout
        .take()
        .ok_or_else(|| {
            HelperError::new(
                "git cat-file did not expose stdout",
                "github-archive-failed",
            )
        })
        .and_then(|mut stdout| {
            io::copy(&mut stdout, &mut file).map(|_| ()).map_err(|err| {
                HelperError::new(
                    format!("could not materialize Git blob {}: {err}", member.object_id),
                    "github-archive-failed",
                )
            })
        });
    if copy_result.is_err() {
        let _ = child.kill();
    }
    let output = child.wait_with_output().map_err(|err| {
        HelperError::new(
            format!("could not wait for git cat-file: {err}"),
            "github-archive-failed",
        )
    })?;
    copy_result?;
    if !output.status.success() {
        return Err(HelperError::new(
            format!(
                "git cat-file failed for {} ({}): {}",
                member.path,
                member.object_id,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
            "github-archive-failed",
        ));
    }
    file.flush()?;
    #[cfg(unix)]
    fs::set_permissions(
        &destination,
        fs::Permissions::from_mode(if member.mode == "100755" {
            0o700
        } else {
            0o600
        }),
    )?;
    Ok(())
}

fn verify_git_baseline_unchanged(
    root: &Path,
    expected_branch: &str,
    expected_head: &str,
) -> Result<(), HelperError> {
    require_clean_worktree(root).map_err(|err| {
        HelperError::new(
            format!("Git worktree changed while preparing handoff: {err}"),
            "github-baseline-moved",
        )
    })?;
    let branch = current_branch(root)?;
    let head = git_head(root).ok_or_else(|| {
        HelperError::new(
            "git HEAD disappeared while preparing handoff",
            "github-baseline-moved",
        )
    })?;
    if branch != expected_branch || head != expected_head {
        return Err(HelperError::new(
            format!(
                "Git baseline moved while preparing handoff: expected {expected_branch}@{expected_head}, found {branch}@{head}"
            ),
            "github-baseline-moved",
        ));
    }
    Ok(())
}

fn remote_branch_sha(root: &Path, remote: &str, branch: &str) -> Result<String, HelperError> {
    let remote_ref = format!("refs/heads/{branch}");
    let proc = run_github_git(
        root,
        remote,
        ["ls-remote", "--heads", remote, remote_ref.as_str()],
    );
    if !proc.success() {
        return Err(HelperError::new(
            format!(
                "could not resolve {remote}/{branch}: {}",
                git_output_tail(&proc)
            ),
            "github-remote-ref-missing",
        ));
    }
    let matches = proc
        .stdout
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let oid = fields.next()?;
            let name = fields.next()?;
            (fields.next().is_none() && name == remote_ref).then_some(oid.to_string())
        })
        .collect::<Vec<_>>();
    if matches.len() != 1 || !valid_git_object_id(&matches[0]) {
        return Err(HelperError::new(
            format!("{remote}/{branch} did not resolve to exactly one valid commit object"),
            "github-remote-ref-missing",
        ));
    }
    Ok(matches[0].clone())
}

fn verified_git_pull(
    root: &Path,
    expected_remote: &str,
    branch: &str,
    baseline: &str,
    lock_timeout_seconds: f64,
) -> Value {
    verified_git_pull_with_post_validation(
        root,
        expected_remote,
        branch,
        baseline,
        lock_timeout_seconds,
        || {},
    )
}

fn verified_git_pull_with_post_validation<F>(
    root: &Path,
    expected_remote: &str,
    branch: &str,
    baseline: &str,
    lock_timeout_seconds: f64,
    post_validation: F,
) -> Value
where
    F: FnOnce(),
{
    let remote_ref = format!("refs/heads/{branch}");
    let mut report = json!({
        "ok": false,
        "command": format!("isolated git fetch --no-tags <validated-url> {remote_ref}:refs/webai/remote; materialize candidate; git bundle unbundle <verified-bundle>; git merge --ff-only <verified-sha>"),
        "expected_remote": expected_remote,
        "branch": branch,
        "remote_ref": remote_ref,
        "baseline_head": baseline,
    });

    let _lock = match WorktreeLock::new(root, lock_timeout_seconds, 0.5) {
        Ok(lock) => lock,
        Err(err) => {
            return github_pull_failure(
                report,
                "github-worktree-locked",
                format!("could not lock GitHub handoff worktree: {err}"),
            )
        }
    };

    let status = run_git(root, ["status", "--porcelain", "--untracked-files=all"]);
    if !status.success() || !status.stdout.trim().is_empty() {
        return github_pull_failure(
            report,
            "github-local-state-mismatch",
            format!(
                "local worktree must be clean before applying GitHub handoff: {}",
                git_output_tail(&status)
            ),
        );
    }
    let local_branch = match current_branch(root) {
        Ok(value) => value,
        Err(err) => {
            return github_pull_failure(report, "github-local-state-mismatch", err.to_string())
        }
    };
    let head_before = git_head(root);
    set_object_field(&mut report, "head_before", json!(head_before));
    if local_branch != branch || head_before.as_deref() != Some(baseline) {
        return github_pull_failure(
            report,
            "github-local-state-mismatch",
            format!(
                "local checkout no longer matches submitted baseline {branch}@{baseline}; found {local_branch}@{}",
                head_before.as_deref().unwrap_or("(missing)")
            ),
        );
    }
    let actual_remote = match validated_origin_transport(root, Some(expected_remote)) {
        Ok(value) => value,
        Err(err) => return github_pull_failure(report, "github-origin-mismatch", err.to_string()),
    };
    set_object_field(&mut report, "actual_remote", json!(actual_remote));
    post_validation();

    let transport = match IsolatedGitTransport::from_local_branch(root, branch, baseline, "receive")
    {
        Ok(value) => value,
        Err(err) => return github_pull_failure(report, &err.kind, err.message),
    };

    let remote_head = match remote_branch_sha(transport.repository(), expected_remote, branch) {
        Ok(value) => value,
        Err(err) => return github_pull_failure(report, &err.kind, err.message),
    };
    set_object_field(&mut report, "remote_head", json!(remote_head));
    if remote_head == baseline {
        return github_pull_failure(
            report,
            "github-no-commit",
            "the advertised remote branch did not advance beyond the submitted baseline",
        );
    }

    let isolated_ref = "refs/webai/remote";
    let fetch_refspec = format!("{remote_ref}:{isolated_ref}");
    let fetch = run_github_git(
        transport.repository(),
        expected_remote,
        [
            "fetch",
            "--no-tags",
            expected_remote,
            fetch_refspec.as_str(),
        ],
    );
    set_object_field(
        &mut report,
        "fetch_output_tail",
        json!(git_output_tail(&fetch)),
    );
    if !fetch.success() {
        return github_pull_failure(
            report,
            "github-fetch-failed",
            "could not fetch the advertised remote branch",
        );
    }
    let isolated_commit = format!("{isolated_ref}^{{commit}}");
    let fetched = run_git(
        transport.repository(),
        [
            "rev-parse",
            "--verify",
            "--end-of-options",
            isolated_commit.as_str(),
        ],
    );
    let fetched_head = fetched.stdout.trim().to_string();
    set_object_field(&mut report, "fetched_head", json!(fetched_head));
    if !fetched.success() || fetched_head != remote_head {
        return github_pull_failure(
            report,
            "github-remote-moved",
            "the fetched commit did not match the advertised remote branch SHA",
        );
    }
    let ancestor = run_git(
        transport.repository(),
        [
            "merge-base",
            "--is-ancestor",
            baseline,
            remote_head.as_str(),
        ],
    );
    if !ancestor.success() {
        return github_pull_failure(
            report,
            "github-non-descendant",
            "the remote result is not a descendant of the submitted baseline",
        );
    }
    if let Err(err) = verify_git_baseline_unchanged(root, branch, baseline) {
        return github_pull_failure(report, "github-local-state-mismatch", err.to_string());
    }
    let remote_before_merge =
        match remote_branch_sha(transport.repository(), expected_remote, branch) {
            Ok(value) => value,
            Err(err) => return github_pull_failure(report, &err.kind, err.message),
        };
    if remote_before_merge != remote_head {
        return github_pull_failure(
            report,
            "github-remote-moved",
            "the remote branch changed while the verified result was being fetched",
        );
    }

    let range = format!("{baseline}..{remote_head}");
    let changed = run_git(
        transport.repository(),
        ["diff", "--name-only", range.as_str()],
    );
    let changed_files = if changed.success() {
        changed
            .stdout
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };

    if let Err(err) = transport.materialize_candidate(&fetched_head) {
        return github_pull_failure(report, &err.kind, err.message);
    }
    if let Err(err) = validated_origin_transport(root, Some(expected_remote)) {
        return github_pull_failure(report, "github-origin-mismatch", err.to_string());
    }
    let bundle = match transport.bundle_ref(isolated_ref) {
        Ok(value) => value,
        Err(err) => return github_pull_failure(report, &err.kind, err.message),
    };
    let import = run_git(
        root,
        ["bundle", "unbundle", bundle.to_string_lossy().as_ref()],
    );
    set_object_field(
        &mut report,
        "bundle_import_output_tail",
        json!(git_output_tail(&import)),
    );
    if !import.success() {
        return github_pull_failure(
            report,
            "github-candidate-import-failed",
            "could not import the isolated verified result into the caller repository",
        );
    }
    let imported = run_git(
        root,
        [
            "rev-parse",
            "--verify",
            "--end-of-options",
            format!("{fetched_head}^{{commit}}").as_str(),
        ],
    );
    if !imported.success() || imported.stdout.trim() != fetched_head {
        return github_pull_failure(
            report,
            "github-candidate-import-failed",
            "caller repository did not import the exact isolated result object",
        );
    }
    if let Err(err) = verify_git_baseline_unchanged(root, branch, baseline) {
        return github_pull_failure(report, "github-local-state-mismatch", err.to_string());
    }

    let merge = run_git(root, ["merge", "--ff-only", fetched_head.as_str()]);
    set_object_field(
        &mut report,
        "merge_output_tail",
        json!(git_output_tail(&merge)),
    );
    let head_after = git_head(root);
    set_object_field(&mut report, "head_after", json!(head_after));
    if !merge.success() || head_after.as_deref() != Some(remote_head.as_str()) {
        return github_pull_failure_with_rollback(
            report,
            root,
            branch,
            baseline,
            "github-merge-failed",
            "fast-forward did not leave the local branch at the verified remote SHA",
        );
    }
    let final_status = run_git(root, ["status", "--porcelain", "--untracked-files=all"]);
    let final_branch = current_branch(root).ok();
    if !final_status.success()
        || !final_status.stdout.trim().is_empty()
        || final_branch.as_deref() != Some(branch)
    {
        return github_pull_failure_with_rollback(
            report,
            root,
            branch,
            baseline,
            "github-post-merge-mismatch",
            "local repository identity or cleanliness changed during verified fast-forward",
        );
    }
    set_object_field(&mut report, "changed_files", json!(changed_files));
    set_object_field(&mut report, "ok", json!(true));
    report
}

fn github_pull_failure_with_rollback(
    mut report: Value,
    root: &Path,
    branch: &str,
    baseline: &str,
    kind: &str,
    message: impl Into<String>,
) -> Value {
    let reset = run_git(root, ["reset", "--hard", baseline]);
    let clean = run_git(root, ["clean", "-fd"]);
    let restored_head = git_head(root);
    let restored_branch = current_branch(root).ok();
    let restored_status = run_git(root, ["status", "--porcelain", "--untracked-files=all"]);
    let rollback_ok = reset.success()
        && clean.success()
        && restored_head.as_deref() == Some(baseline)
        && restored_branch.as_deref() == Some(branch)
        && restored_status.success()
        && restored_status.stdout.trim().is_empty();
    set_object_field(&mut report, "rollback_ok", json!(rollback_ok));
    if !rollback_ok {
        set_object_field(
            &mut report,
            "rollback_error",
            json!(format!(
                "could not restore exact baseline after failed GitHub handoff: {}",
                [git_output_tail(&reset), git_output_tail(&clean)].join("; ")
            )),
        );
    }
    github_pull_failure(report, kind, message)
}

fn github_pull_failure(mut report: Value, kind: &str, message: impl Into<String>) -> Value {
    set_object_field(&mut report, "error_kind", json!(kind));
    set_object_field(&mut report, "error_message", json!(message.into()));
    report
}

fn github_pull_applied(pull: &Value) -> bool {
    if pull.get("ok").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    let baseline = pull.get("baseline_head").and_then(Value::as_str);
    let before = pull.get("head_before").and_then(Value::as_str);
    let remote = pull.get("remote_head").and_then(Value::as_str);
    let fetched = pull.get("fetched_head").and_then(Value::as_str);
    let after = pull.get("head_after").and_then(Value::as_str);
    matches!(
        (baseline, before, remote, fetched, after),
        (Some(baseline), Some(before), Some(remote), Some(fetched), Some(after))
            if !baseline.is_empty()
                && baseline == before
                && remote == fetched
                && fetched == after
                && baseline != after
    )
}

fn git_remote_url(root: &Path) -> Result<String, HelperError> {
    validated_origin_transport(root, None)
}

fn current_branch(root: &Path) -> Result<String, HelperError> {
    let proc = run_git(root, ["branch", "--show-current"]);
    let branch = proc.stdout.trim();
    if proc.success() && !branch.is_empty() {
        Ok(branch.to_string())
    } else {
        Err(HelperError::new(
            "GitHub handoff requires a named branch; detached HEAD is not supported",
            "github-branch-missing",
        ))
    }
}

fn github_web_url(remote: &str) -> Option<String> {
    github_name_with_owner(remote).map(|identity| format!("https://github.com/{identity}"))
}

fn github_name_with_owner(remote: &str) -> Option<String> {
    let trimmed = remote.trim().trim_end_matches('/').trim_end_matches(".git");
    let identity = trimmed
        .strip_prefix("git@github.com:")
        .or_else(|| trimmed.strip_prefix("ssh://git@github.com/"))
        .or_else(|| trimmed.strip_prefix("https://github.com/"))?;
    let mut parts = identity.split('/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    if owner.is_empty() || repo.is_empty() || parts.next().is_some() {
        return None;
    }
    if !owner
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
        || !repo
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

fn git_output_tail(output: &GitOutput) -> String {
    let mut combined = output.stdout.clone();
    if !output.stderr.is_empty() {
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str(&output.stderr);
    }
    combined
        .lines()
        .rev()
        .take(20)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod capability_persistence_tests {
    use super::*;

    #[test]
    fn submitted_task_json_persists_capability_with_private_permissions() {
        let dir = unique_temp_dir();
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("submitted-task.json");
        let submitted = json!({"task_id":"task-1","capability":"cap-1"});

        write_submitted_json(&path, &submitted).unwrap();

        let parsed = read_json(&path).unwrap();
        assert_eq!(
            task_capability_from_value(&parsed).as_deref(),
            Some("cap-1")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn resume_reuses_persisted_capability_and_fallback_mints_valid_one() {
        let submitted = json!({"task_id":"task-1","capability":"cap-existing"});
        assert_eq!(
            task_capability_from_value(&submitted).as_deref(),
            Some("cap-existing")
        );

        let key = vec![0x33; 32];
        let fresh = fallback_task_capability(&key, "task-1");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!(TaskCapability::verify(&key, &fresh, "task-1", now).is_ok());
    }

    #[test]
    fn persisted_followups_are_reused_and_prefetch_flags_are_explicit() {
        let submitted = json!({
            "github": {"needs_github_prefetch": true, "needs_drive_prefetch": false},
            "sandbox_followup": {"task_id": "task-pro", "capability": "cap-pro"},
        });
        assert!(github_handoff_flag(&submitted, "needs_github_prefetch"));
        assert!(!github_handoff_flag(&submitted, "needs_drive_prefetch"));
        assert_eq!(
            persisted_followup(&submitted, "sandbox_followup"),
            Some(("task-pro".to_string(), Some("cap-pro".to_string())))
        );
        assert_eq!(persisted_followup(&submitted, "publish_followup"), None);
    }

    fn unique_temp_dir() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        env::temp_dir().join(format!("webai-implement-cap-test-{nanos}"))
    }
}

fn run_lifecycle(
    mut args: Args,
    token: Option<String>,
    mut base_url: String,
    out_dir: PathBuf,
    mut worktree: Option<PathBuf>,
) -> Result<i32, RunError> {
    if args.resume.is_some() {
        if let Some(saved) = read_json(&out_dir.join("submitted-task.json")) {
            if let Some(request) = saved.get("request") {
                if args.task.is_none() {
                    args.task = request
                        .get("task")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                }
                if args.context.is_empty() {
                    args.context = string_array(request.get("context"));
                }
                if args.validation.is_empty() {
                    args.validation = string_array(request.get("validation"));
                }
                if args.gdrive_ref.is_empty() {
                    args.gdrive_ref = string_array(request.get("gdrive_refs"));
                }
                if request
                    .get("github_gdrive")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    args.github_gdrive = true;
                }
                if worktree.is_none() {
                    worktree = request
                        .get("worktree")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .map(PathBuf::from);
                }
            }
        }
    }

    if !args.no_apply && !args.apply_only && !args.dry_run && worktree.is_none() {
        return Err(HelperError::new(
            "--worktree is required; interrupted runs created by older versions must pass it again with --resume",
            "bad-args",
        )
        .into());
    }

    let service_bearer = if args.apply_only {
        None
    } else {
        creds::service_bearer(token.as_deref())?
    };
    let token_ref = service_bearer.as_deref();
    let mut signing_key_loaded = false;
    let mut signing_key = None;

    if args.apply_only {
        let submitted = read_json(&out_dir.join("submitted-task.json"));
        let daemon_out = submitted
            .as_ref()
            .and_then(|v| v.get("daemon_out_dir"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let mut reply_path = out_dir.join("reply.md");
        if !reply_path.exists() {
            if let Some(daemon_out) = &daemon_out {
                reply_path = daemon_out.join("reply.md");
            }
        }
        if !reply_path.exists() {
            return Err(HelperError::new(
                "--apply-only: no captured reply.md to apply.",
                "apply-only-no-reply",
            )
            .into());
        }
        let worktree = worktree
            .ok_or_else(|| HelperError::new("--apply-only requires --worktree.", "bad-args"))?;
        let reply_text = fs::read_to_string(&reply_path)?;
        let submit_head = submitted.as_ref().and_then(submit_head_from_submitted);
        match apply_result_with_submit_head(
            &reply_text,
            &worktree,
            &out_dir,
            daemon_out.as_deref(),
            submit_head,
            args.lock_timeout_seconds,
        ) {
            Ok(report) => {
                let summary = summary_value(SummaryInputs {
                    status: "done",
                    out_dir: &out_dir,
                    submitted: submitted.as_ref(),
                    report: Some(&report),
                    requested_validations: &[],
                    applied: None,
                    validations: None,
                    mode: Mode::Implement,
                    reply_text: None,
                });
                write_json(&out_dir.join("final-summary.json"), &summary)?;
                emit(&summary);
                Ok(0)
            }
            Err(err) => {
                let mut summary = json!({
                    "status": "manual-apply",
                    "task_id": submitted.as_ref().and_then(|s| s.get("task_id")).cloned().unwrap_or(Value::Null),
                    "out_dir": out_dir.display().to_string(),
                    "apply_method": "patch",
                    "applied": false,
                    "manual_apply_reason": manual_apply_reason(&err),
                    "reply": reply_path.display().to_string(),
                    "next_action": "apply manually from reply.md; tree left clean",
                });
                copy_warnings_from_submitted(&mut summary, submitted.as_ref());
                write_json(&out_dir.join("final-summary.json"), &summary)?;
                emit(&summary);
                Ok(3)
            }
        }
    } else {
        let mut submitted;
        let task_id;
        let mut capability: Option<String>;

        if args.resume.is_none() {
            let task = match args.task.as_deref() {
                Some(task) if !task.is_empty() => task,
                _ => {
                    let summary = json!({
                        "status": "error",
                        "error_kind": "bad-args",
                        "error_message": "--task required",
                    });
                    emit(&summary);
                    return Ok(2);
                }
            };
            let git_snapshot_mode = args.mode.uses_git_snapshot(args.tmp, worktree.is_some());
            let github = if git_snapshot_mode {
                prepare_github_handoff(
                    worktree.as_deref(),
                    &out_dir,
                    args.dry_run,
                    args.github_gdrive,
                    args.lock_timeout_seconds,
                )?
            } else {
                None
            };
            let needs_github_prefetch = args.github_gdrive
                && github
                    .as_ref()
                    .map(|handoff| handoff.archive.is_none())
                    .unwrap_or(false);
            let needs_drive_prefetch = args.github_gdrive && !args.gdrive_ref.is_empty();
            let prefetch_turns =
                usize::from(needs_github_prefetch) + usize::from(needs_drive_prefetch);
            let prefetch_required = prefetch_turns > 0;
            let handoff_turns = if args.github_gdrive {
                2 + prefetch_turns
            } else {
                1
            };
            // S3-c3: `--attach-dir` packs the whole directory into ONE gate-built
            // archive (members scanned+hashed behind the packer's O_NOFOLLOW walk),
            // the overview / 512 MB path. It bypasses the per-file `consider()` loop
            // (the archive is a zip that path rejects, and its members are already
            // vetted). Otherwise the explicit/tracked per-file attach path is used.
            let (attachments, attach_rel, overview_enum, overview_redactions) =
                if let Some(github) = &github {
                    let mut files = github.archive.iter().cloned().collect::<Vec<_>>();
                    files.extend(collect_handoff_attachments(&args.attach, None)?);
                    let rel = files
                        .iter()
                        .map(|path| {
                            path.file_name()
                                .map(|name| name.to_string_lossy().into_owned())
                                .unwrap_or_else(|| path.display().to_string())
                        })
                        .collect();
                    (files, rel, None, Vec::new())
                } else if let Some(root) = args.attach_dir.first() {
                    let bundle = build_overview_archive(root, &args.exclude, &out_dir)?;
                    let rel = vec![bundle
                        .archive
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "workspace.webai-archive".to_string())];
                    (
                        vec![bundle.archive],
                        rel,
                        Some(bundle.enumeration),
                        bundle.redactions,
                    )
                } else {
                    let profile_worktree = if args.attach_profile.as_deref() == Some("tracked") {
                        worktree.as_deref()
                    } else {
                        None
                    };
                    let attachments = collect_attachments(&args.attach, profile_worktree)?;
                    let attach_rel = attachments
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>();
                    (attachments, attach_rel, None, Vec::new())
                };
            // Overview output contract: the bundle manifest of what the archive
            // includes / leaves ignored / explicitly excludes / had secret-shaped
            // spans redacted (all visible, not silent).
            let bundle_manifest = overview_enum.as_ref().map(|en| {
                json!({
                    "root": en.root.display().to_string(),
                    "included": en.files.len(),
                    "ignored": en.ignored,
                    "excluded": en
                        .excluded
                        .iter()
                        .map(|(rel, glob)| json!({ "path": rel, "excluded_by": glob }))
                        .collect::<Vec<_>>(),
                    "redacted": overview_redactions
                        .iter()
                        .map(|(rel, spans)| json!({ "path": rel, "redacted_spans": spans }))
                        .collect::<Vec<_>>(),
                })
            });
            let omitted: Vec<String> = Vec::new();

            // The daemon opens each attachment by the path we send it, so it MUST be the
            // absolute on-disk path — never the display basename. `attach_rel` is the
            // human-facing list (absolute for per-file attachments, but just the archive
            // basename for an overview, which the daemon could not resolve against its own
            // cwd). Always submit the absolute `attachments` paths.
            let submit_paths: Vec<String> = attachments
                .iter()
                .map(|p| p.display().to_string())
                .collect();

            // Base-drift recording (additive): capture the worktree's base HEAD + per-file
            // preimages of each attached worktree file BEFORE the dry-run early return, so apply can
            // later detect the worktree drifting from the versions Pro diffed against. It is harmless
            // in dry-run / review (apply never runs) and absent build-context falls back to today's
            // behavior. Persist it and reference it from submitted-task.json.
            let build_ctx = record_build_context(worktree.as_deref(), &attachments);
            let build_ctx_path = write_build_context(&out_dir, &build_ctx)?;
            let topic = task
                .lines()
                .next()
                .unwrap_or(task)
                .chars()
                .take(60)
                .collect::<String>();
            // Mode-specific brief: overview gets the unpack/verify-manifest/
            // read-workflow-first prompt; review is text-only; default implement uses
            // GitHub handoff; --tmp implement keeps the legacy patch-as-truth prompt.
            let review_baseline = github.as_ref().map(review_baseline_from_handoff);
            let brief = if args.mode.is_overview() {
                build_overview_brief(&topic, task, &args.context, &attach_rel)
            } else if args.mode.is_text_output() {
                build_review_brief(
                    &topic,
                    task,
                    &args.context,
                    &attach_rel,
                    review_baseline.as_ref(),
                )
            } else if let Some(github) = &github {
                if args.github_gdrive {
                    if !prefetch_required {
                        build_github_gdrive_handoff_brief(
                            &topic,
                            task,
                            &args.context,
                            &args.validation,
                            &attach_rel,
                            github.web_url.as_deref().or(github.remote_url.as_deref()),
                            &github.branch,
                            &github.head,
                            &args.gdrive_ref,
                        )
                    } else if needs_github_prefetch {
                        build_github_prefetch_brief(
                            github.web_url.as_deref().or(github.remote_url.as_deref()),
                            &github.branch,
                            &github.head,
                        )
                    } else {
                        build_gdrive_prefetch_brief(
                            github.web_url.as_deref().or(github.remote_url.as_deref()),
                            &github.branch,
                            &github.head,
                            &args.gdrive_ref,
                        )
                    }
                } else {
                    build_github_brief(
                        &topic,
                        task,
                        &args.context,
                        &args.validation,
                        &attach_rel,
                        github.web_url.as_deref().or(github.remote_url.as_deref()),
                        &github.branch,
                        &github.head,
                        github.owner.as_deref().unwrap_or("owner"),
                    )
                }
            } else {
                build_brief(&topic, task, &args.context, &args.validation, &attach_rel)
            };
            let prompt_policy_warning = if args.tmp {
                check_prompt_secret_policy(&brief, args.allow_secret_like_prompt)?
            } else {
                None
            };
            fs::write(out_dir.join("implement.md"), &brief)?;
            let disclosure = write_disclosure(&out_dir, &attachments, &omitted, &base_url)?;

            if args.dry_run {
                let mut planned = json!({
                    "provider": "chatgpt",
                    "prompt_file": out_dir.join("implement.md").display().to_string(),
                    "attachments": attach_rel,
                    "submit_attachment_paths": submit_paths.clone(),
                    "base_url": base_url,
                    "model": if prefetch_required { "chatgpt-thinking-max" } else if args.github_gdrive { "chatgpt-pro-sandbox" } else { "chatgpt-pro" },
                    "handoff_turns": handoff_turns,
                });
                if let Some(warning) = &prompt_policy_warning {
                    set_object_field(&mut planned, "warnings", json!([warning.clone()]));
                }
                write_json(&out_dir.join("planned-submit.json"), &planned)?;
                let mut summary = json!({
                    "status": "dry-run",
                    "out_dir": out_dir.display().to_string(),
                    "brief": out_dir.join("implement.md").display().to_string(),
                    "disclosure": disclosure.display().to_string(),
                    "planned_submit": out_dir.join("planned-submit.json").display().to_string(),
                    "attachments": planned.get("attachments").cloned().unwrap_or_else(|| json!([])),
                    "next_action": "review disclosure.txt, then rerun without --dry-run",
                });
                if let Some(bm) = &bundle_manifest {
                    set_object_field(&mut summary, "bundle_manifest", bm.clone());
                }
                if let Some(github) = &github {
                    set_object_field(
                        &mut summary,
                        "github",
                        json!({
                            "mode": "github-handoff",
                            "remote": github.remote_url.clone(),
                            "url": github.web_url.clone(),
                            "branch": github.branch.clone(),
                            "head": github.head.clone(),
                            "remote_ref": github.remote_ref.clone(),
                            "remote_head": github.remote_head.clone(),
                            "archive": github.archive.as_ref().map(|path| path.display().to_string()),
                            "archive_bytes": github.archive_bytes,
                            "needs_github_prefetch": needs_github_prefetch,
                            "needs_drive_prefetch": needs_drive_prefetch,
                            "handoff_turns": handoff_turns,
                            "push": github.push.clone(),
                        }),
                    );
                }
                if let Some(warning) = &prompt_policy_warning {
                    set_object_field(&mut summary, "warnings", json!([warning.clone()]));
                }
                write_json(&out_dir.join("final-summary.json"), &summary)?;
                emit(&summary);
                return Ok(0);
            }

            let mut submit_head = None;
            if let Some(worktree) = &worktree {
                if !args.no_apply {
                    let root = git_root(worktree)?;
                    require_clean_worktree(&root)?;
                    submit_head = git_head(&root);
                } else if let Ok(root) = git_root(worktree) {
                    submit_head = git_head(&root);
                }
            }

            let lease = args.workflow_lease.clone();
            let connector_intermediate_capability = if prefetch_required {
                Some(mint_connector_intermediate_capability(
                    &mut signing_key_loaded,
                    &mut signing_key,
                )?)
            } else {
                None
            };

            let control = crate::daemon::LaunchdControl::new(&base_url);
            let sub = crate::daemon::submit_with_coldstart(
                || {
                    submit_with_options(
                        &base_url,
                        token_ref,
                        &brief,
                        &submit_paths,
                        SubmitOptions {
                            lease: lease.as_deref(),
                            intent: Some(args.mode.intent()),
                            temporary: args.tmp,
                            workflow_task_id: args.workflow_task_id.as_deref(),
                            auto_workflow: args.auto_workflow,
                            model: Some(if prefetch_required {
                                "chatgpt-thinking-max"
                            } else if args.github_gdrive {
                                "chatgpt-pro-sandbox"
                            } else {
                                "chatgpt-pro"
                            }),
                            connector_intermediate_capability: connector_intermediate_capability
                                .as_deref(),
                            ..SubmitOptions::default()
                        },
                    )
                },
                &control,
                crate::daemon::ColdstartBudget::default(),
            )?;
            let task_id_value = sub.get("task_id").cloned().unwrap_or(Value::Null);
            task_id = value_to_task_id(&task_id_value).unwrap_or_default();
            capability = task_capability_from_value(&sub);
            submitted = json!({
                "task_id": task_id_value,
                "base_url": base_url,
                "attachments": attach_rel,
                "request": {
                    "task": task,
                    "context": args.context.clone(),
                    "validation": args.validation.clone(),
                    "worktree": worktree.as_ref().map(|path| path.display().to_string()),
                    "github_gdrive": args.github_gdrive,
                    "gdrive_refs": args.gdrive_ref.clone(),
                },
            });
            if let Some(capability) = &capability {
                set_object_field(&mut submitted, "capability", json!(capability));
            }
            if let Some(head) = submit_head {
                set_object_field(&mut submitted, "submit_head", json!(head));
            }
            set_object_field(
                &mut submitted,
                "build_context",
                json!(build_ctx_path.display().to_string()),
            );
            if let Some(bm) = &bundle_manifest {
                set_object_field(&mut submitted, "bundle_manifest", bm.clone());
            }
            if let Some(github) = &github {
                set_object_field(
                    &mut submitted,
                    "github",
                    json!({
                        "mode": "github-handoff",
                        "remote": github.remote_url.clone(),
                        "url": github.web_url.clone(),
                        "branch": github.branch.clone(),
                        "head": github.head.clone(),
                        "remote_ref": github.remote_ref.clone(),
                        "remote_head": github.remote_head.clone(),
                        "archive": github.archive.as_ref().map(|path| path.display().to_string()),
                        "archive_bytes": github.archive_bytes,
                        "needs_github_prefetch": needs_github_prefetch,
                        "needs_drive_prefetch": needs_drive_prefetch,
                        "handoff_turns": handoff_turns,
                        "push": github.push.clone(),
                    }),
                );
            }
            if let Some(warning) = prompt_policy_warning {
                set_object_field(&mut submitted, "warnings", json!([warning]));
            }
            write_submitted_json(&out_dir.join("submitted-task.json"), &submitted)?;
        } else {
            submitted = read_json(&out_dir.join("submitted-task.json")).ok_or_else(|| {
                HelperError::new(
                    "--resume: no submitted-task.json with a task_id.",
                    "resume-no-task",
                )
            })?;
            task_id = submitted
                .get("task_id")
                .and_then(value_to_task_id)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    HelperError::new(
                        "--resume: no submitted-task.json with a task_id.",
                        "resume-no-task",
                    )
                })?;
            if let Some(saved_base) = submitted.get("base_url").and_then(Value::as_str) {
                base_url = saved_base.to_string();
            }
            capability = task_capability_from_value(&submitted);
            if capability.is_none() {
                if let Some(key) = signing_key_once(&mut signing_key_loaded, &mut signing_key)? {
                    capability = Some(fallback_task_capability(key, &task_id));
                    if let Some(capability) = &capability {
                        set_object_field(&mut submitted, "capability", json!(capability));
                        write_submitted_json(&out_dir.join("submitted-task.json"), &submitted)?;
                    }
                }
            }
        }

        let deadline = deadline_from_minutes(args.timeout_minutes);
        let result = poll_result(
            &base_url,
            token_ref,
            capability.as_deref(),
            &task_id,
            deadline,
        )?;
        let daemon_out = result
            .get("out_dir")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        set_object_field(
            &mut submitted,
            "daemon_out_dir",
            daemon_out
                .as_ref()
                .map(|p| json!(p.display().to_string()))
                .unwrap_or(Value::Null),
        );
        let conversation_url =
            conversation_url_from_daemon_out(daemon_out.as_deref()).or_else(|| {
                submitted
                    .get("conversation_url")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
            });
        if let Some(url) = &conversation_url {
            set_object_field(&mut submitted, "conversation_url", json!(url));
        }
        write_submitted_json(&out_dir.join("submitted-task.json"), &submitted)?;

        if let Some(result_error) = terminal_result_error(&result) {
            let mut summary = json!({
                "status": "error",
                "task_id": task_id,
                "out_dir": out_dir.display().to_string(),
                "daemon_out_dir": daemon_out.as_ref().map(|p| p.display().to_string()),
                "error_kind": result_error.kind,
                "error_message": result_error.message,
                "next_action": "inspect daemon_out_dir; fix and rerun",
            });
            copy_warnings_from_submitted(&mut summary, Some(&submitted));
            write_json(&out_dir.join("final-summary.json"), &summary)?;
            emit(&summary);
            return Ok(2);
        }

        if !args.tmp && conversation_url.is_none() {
            let mut summary = json!({
                "status": "error",
                "task_id": task_id,
                "out_dir": out_dir.display().to_string(),
                "daemon_out_dir": daemon_out.as_ref().map(|p| p.display().to_string()),
                "error_kind": "conversation-identity-missing",
                "error_message": "persistent ChatGPT task completed without a canonical conversation URL",
                "next_action": "inspect daemon_out_dir; do not treat the reply as a reusable session",
            });
            copy_warnings_from_submitted(&mut summary, Some(&submitted));
            write_json(&out_dir.join("final-summary.json"), &summary)?;
            emit(&summary);
            return Ok(2);
        }

        let mut reply_text = result
            .get("result_text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let needs_github_prefetch = github_handoff_flag(&submitted, "needs_github_prefetch");
        let needs_drive_prefetch =
            github_handoff_flag(&submitted, "needs_drive_prefetch") || !args.gdrive_ref.is_empty();
        let prefetch_required = needs_github_prefetch || needs_drive_prefetch;
        if args.github_gdrive && prefetch_required {
            let root_prefetch_reply = if needs_github_prefetch {
                "github-prefetch-reply.md"
            } else {
                "gdrive-prefetch-reply.md"
            };
            fs::write(out_dir.join(root_prefetch_reply), &reply_text)?;
            let github = submitted.get("github").ok_or_else(|| {
                HelperError::new(
                    "--github-gdrive run is missing persisted GitHub handoff metadata",
                    "github-handoff-missing",
                )
            })?;
            let repo = github
                .get("url")
                .and_then(Value::as_str)
                .or_else(|| github.get("remote").and_then(Value::as_str))
                .map(str::to_string);
            let branch = github
                .get("branch")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    HelperError::new("GitHub handoff branch is missing", "github-handoff-missing")
                })?
                .to_string();
            let baseline = github
                .get("head")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    HelperError::new(
                        "GitHub handoff baseline commit is missing",
                        "github-handoff-missing",
                    )
                })?
                .to_string();

            if needs_github_prefetch && needs_drive_prefetch {
                let drive_brief = build_gdrive_prefetch_brief(
                    repo.as_deref(),
                    &branch,
                    &baseline,
                    &args.gdrive_ref,
                );
                fs::write(out_dir.join("gdrive-prefetch.md"), &drive_brief)?;
                let (drive_task_id, drive_capability) = if let Some(existing) =
                    persisted_followup(&submitted, "drive_prefetch_followup")
                {
                    existing
                } else {
                    let parent_capability = capability.as_deref().ok_or_else(|| {
                        HelperError::new(
                            "root task capability is unavailable; cannot authorize Drive prefetch follow-up",
                            "followup-capability-missing",
                        )
                    })?;
                    let connector_capability = mint_connector_intermediate_capability(
                        &mut signing_key_loaded,
                        &mut signing_key,
                    )?;
                    let followup = submit_with_options(
                        &base_url,
                        token_ref,
                        &drive_brief,
                        &[],
                        SubmitOptions {
                            intent: Some("ask"),
                            temporary: false,
                            parent_task_id: Some(&task_id),
                            parent_capability: Some(parent_capability),
                            model: Some("chatgpt-thinking-max"),
                            connector_intermediate_capability: Some(&connector_capability),
                            ..SubmitOptions::default()
                        },
                    )?;
                    let drive_task_id = followup
                        .get("task_id")
                        .and_then(value_to_task_id)
                        .filter(|id| !id.is_empty())
                        .ok_or_else(|| {
                            HelperError::new(
                                "Drive prefetch follow-up returned no task_id",
                                "followup-submit-invalid",
                            )
                        })?;
                    let drive_capability = task_capability_from_value(&followup);
                    set_object_field(
                        &mut submitted,
                        "drive_prefetch_followup",
                        json!({
                            "task_id": drive_task_id,
                            "capability": drive_capability,
                            "status": "submitted",
                        }),
                    );
                    write_submitted_json(&out_dir.join("submitted-task.json"), &submitted)?;
                    (drive_task_id, drive_capability)
                };
                let drive_result = poll_result(
                    &base_url,
                    token_ref,
                    drive_capability.as_deref(),
                    &drive_task_id,
                    deadline_from_minutes(args.timeout_minutes),
                )?;
                let drive_status = drive_result
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let drive_reply = drive_result
                    .get("result_text")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                fs::write(out_dir.join("gdrive-prefetch-reply.md"), drive_reply)?;
                set_object_field(
                    &mut submitted,
                    "drive_prefetch_followup",
                    json!({
                        "task_id": drive_task_id,
                        "capability": drive_capability,
                        "status": drive_status,
                        "daemon_out_dir": drive_result.get("out_dir").cloned().unwrap_or(Value::Null),
                        "reply": out_dir.join("gdrive-prefetch-reply.md").display().to_string(),
                    }),
                );
                write_submitted_json(&out_dir.join("submitted-task.json"), &submitted)?;
                if let Some(result_error) = terminal_result_error(&drive_result) {
                    let summary = json!({
                        "status": "error",
                        "task_id": task_id,
                        "followup_task_id": drive_task_id,
                        "out_dir": out_dir.display().to_string(),
                        "error_kind": result_error.kind,
                        "error_message": result_error.message,
                        "next_action": "inspect the Drive prefetch follow-up; the Pro turn was not started",
                    });
                    write_json(&out_dir.join("final-summary.json"), &summary)?;
                    emit(&summary);
                    return Ok(2);
                }
            }
            let task = args.task.as_deref().ok_or_else(|| {
                HelperError::new(
                    "--github-gdrive resume requires the original --task",
                    "resume-task-missing",
                )
            })?;
            let topic = task
                .lines()
                .next()
                .unwrap_or(task)
                .chars()
                .take(60)
                .collect::<String>();
            let attached_names = submitted
                .get("attachments")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let sandbox_brief = build_github_gdrive_handoff_brief(
                &topic,
                task,
                &args.context,
                &args.validation,
                &attached_names,
                repo.as_deref(),
                &branch,
                &baseline,
                &args.gdrive_ref,
            );
            fs::write(out_dir.join("sandbox-implement.md"), &sandbox_brief)?;
            let (pro_task_id, pro_capability) =
                if let Some(existing) = persisted_followup(&submitted, "sandbox_followup") {
                    existing
                } else {
                    let parent_capability = capability.as_deref().ok_or_else(|| {
                        HelperError::new(
                            "root task capability is unavailable; cannot authorize Pro follow-up",
                            "followup-capability-missing",
                        )
                    })?;
                    let pro_followup = submit_with_options(
                        &base_url,
                        token_ref,
                        &sandbox_brief,
                        &[],
                        SubmitOptions {
                            intent: Some("ask"),
                            temporary: false,
                            parent_task_id: Some(&task_id),
                            parent_capability: Some(parent_capability),
                            model: Some("chatgpt-pro-sandbox"),
                            ..SubmitOptions::default()
                        },
                    )?;
                    let pro_task_id = pro_followup
                        .get("task_id")
                        .and_then(value_to_task_id)
                        .filter(|id| !id.is_empty())
                        .ok_or_else(|| {
                            HelperError::new(
                                "Pro follow-up submission returned no task_id",
                                "followup-submit-invalid",
                            )
                        })?;
                    let pro_capability = task_capability_from_value(&pro_followup);
                    set_object_field(
                        &mut submitted,
                        "sandbox_followup",
                        json!({
                            "task_id": pro_task_id,
                            "capability": pro_capability,
                            "status": "submitted",
                        }),
                    );
                    write_submitted_json(&out_dir.join("submitted-task.json"), &submitted)?;
                    (pro_task_id, pro_capability)
                };
            let pro_result = poll_result(
                &base_url,
                token_ref,
                pro_capability.as_deref(),
                &pro_task_id,
                deadline_from_minutes(args.timeout_minutes),
            )?;
            let pro_status = pro_result
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("");
            let pro_reply = pro_result
                .get("result_text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            set_object_field(
                &mut submitted,
                "sandbox_followup",
                json!({
                    "task_id": pro_task_id,
                    "capability": pro_capability,
                    "status": pro_status,
                    "daemon_out_dir": pro_result.get("out_dir").cloned().unwrap_or(Value::Null),
                    "reply": out_dir.join("reply.md").display().to_string(),
                }),
            );
            write_submitted_json(&out_dir.join("submitted-task.json"), &submitted)?;
            if let Some(result_error) = terminal_result_error(&pro_result) {
                let summary = json!({
                    "status": "error",
                    "task_id": task_id,
                    "followup_task_id": pro_task_id,
                    "out_dir": out_dir.display().to_string(),
                    "error_kind": result_error.kind,
                    "error_message": result_error.message,
                    "next_action": "inspect the Pro sandbox follow-up; the publish turn was not started",
                });
                write_json(&out_dir.join("final-summary.json"), &summary)?;
                emit(&summary);
                return Ok(2);
            }
            reply_text = pro_reply;
        }
        fs::write(out_dir.join("reply.md"), &reply_text)?;

        if args.github_gdrive {
            let github = submitted.get("github").ok_or_else(|| {
                HelperError::new(
                    "--github-gdrive run is missing persisted GitHub handoff metadata",
                    "github-handoff-missing",
                )
            })?;
            let repo = github
                .get("url")
                .and_then(Value::as_str)
                .or_else(|| github.get("remote").and_then(Value::as_str));
            let branch = github
                .get("branch")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    HelperError::new("GitHub handoff branch is missing", "github-handoff-missing")
                })?;
            let baseline = github.get("head").and_then(Value::as_str).ok_or_else(|| {
                HelperError::new(
                    "GitHub handoff baseline commit is missing",
                    "github-handoff-missing",
                )
            })?;
            let publish_brief =
                build_github_gdrive_push_brief(repo, branch, baseline, &args.gdrive_ref);
            fs::write(out_dir.join("publish.md"), &publish_brief)?;
            let (followup_task_id, followup_capability) =
                if let Some(existing) = persisted_followup(&submitted, "publish_followup") {
                    existing
                } else {
                    let parent_capability = capability.as_deref().ok_or_else(|| {
                        HelperError::new(
                        "root task capability is unavailable; cannot authorize same-tab follow-up",
                            "followup-capability-missing",
                        )
                    })?;
                    let connector_capability = mint_connector_intermediate_capability(
                        &mut signing_key_loaded,
                        &mut signing_key,
                    )?;
                    let followup = submit_with_options(
                        &base_url,
                        token_ref,
                        &publish_brief,
                        &[],
                        SubmitOptions {
                            intent: Some("ask"),
                            temporary: false,
                            parent_task_id: Some(&task_id),
                            parent_capability: Some(parent_capability),
                            model: Some("chatgpt-thinking-max"),
                            connector_intermediate_capability: Some(&connector_capability),
                            ..SubmitOptions::default()
                        },
                    )?;
                    let followup_task_id = followup
                        .get("task_id")
                        .and_then(value_to_task_id)
                        .filter(|id| !id.is_empty())
                        .ok_or_else(|| {
                            HelperError::new(
                                "follow-up submission returned no task_id",
                                "followup-submit-invalid",
                            )
                        })?;
                    let followup_capability = task_capability_from_value(&followup);
                    set_object_field(
                        &mut submitted,
                        "publish_followup",
                        json!({
                            "task_id": followup_task_id,
                            "capability": followup_capability,
                            "status": "submitted",
                        }),
                    );
                    write_submitted_json(&out_dir.join("submitted-task.json"), &submitted)?;
                    (followup_task_id, followup_capability)
                };
            let followup_result = poll_result(
                &base_url,
                token_ref,
                followup_capability.as_deref(),
                &followup_task_id,
                deadline_from_minutes(args.timeout_minutes),
            )?;
            let followup_status = followup_result
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("");
            let followup_daemon_out = followup_result
                .get("out_dir")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from);
            let followup_reply = followup_result
                .get("result_text")
                .and_then(Value::as_str)
                .unwrap_or("");
            fs::write(out_dir.join("publish-reply.md"), followup_reply)?;
            set_object_field(
                &mut submitted,
                "publish_followup",
                json!({
                    "task_id": followup_task_id,
                    "capability": followup_capability,
                    "status": followup_status,
                    "daemon_out_dir": followup_daemon_out.as_ref().map(|path| path.display().to_string()),
                    "reply": out_dir.join("publish-reply.md").display().to_string(),
                }),
            );
            write_submitted_json(&out_dir.join("submitted-task.json"), &submitted)?;
            if let Some(result_error) = terminal_result_error(&followup_result) {
                let summary = json!({
                    "status": "error",
                    "task_id": task_id,
                    "followup_task_id": followup_task_id,
                    "out_dir": out_dir.display().to_string(),
                    "error_kind": result_error.kind,
                    "error_message": result_error.message,
                    "next_action": "inspect publish follow-up output; the local worktree was not pulled",
                });
                write_json(&out_dir.join("final-summary.json"), &summary)?;
                emit(&summary);
                return Ok(2);
            }
        }

        let github_mode = submitted
            .get("github")
            .and_then(|g| g.get("mode"))
            .and_then(Value::as_str)
            == Some("github-handoff");
        if github_mode && !args.no_apply {
            let worktree = worktree.ok_or_else(|| {
                HelperError::new("--worktree required for GitHub handoff pull", "bad-args")
            })?;
            let root = git_root(&worktree)?;
            let github = submitted.get("github").ok_or_else(|| {
                HelperError::new(
                    "GitHub handoff metadata is missing",
                    "github-handoff-missing",
                )
            })?;
            let expected_remote = github
                .get("remote")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    HelperError::new(
                        "GitHub handoff origin URL is missing",
                        "github-handoff-missing",
                    )
                })?;
            let branch = github
                .get("branch")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    HelperError::new("GitHub handoff branch is missing", "github-handoff-missing")
                })?;
            let baseline = github
                .get("head")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    HelperError::new(
                        "GitHub handoff baseline commit is missing",
                        "github-handoff-missing",
                    )
                })?;
            let pull = verified_git_pull(
                &root,
                expected_remote,
                branch,
                baseline,
                args.lock_timeout_seconds,
            );
            let pull_ok = github_pull_applied(&pull);
            let validations = if pull_ok {
                run_validations(&args.validation, &root)
            } else {
                Vec::new()
            };
            let validations_ok = validations
                .iter()
                .all(|v| v.get("ok").and_then(Value::as_bool).unwrap_or(false));
            let mut summary = summary_value(SummaryInputs {
                status: if pull_ok { "done" } else { "manual-apply" },
                out_dir: &out_dir,
                submitted: Some(&submitted),
                report: None,
                requested_validations: &args.validation,
                applied: Some(pull_ok),
                validations: Some(validations),
                mode: Mode::Implement,
                reply_text: None,
            });
            set_object_field(
                &mut summary,
                "delivery_mode",
                json!(if args.github_gdrive {
                    "github-gdrive"
                } else {
                    "github"
                }),
            );
            set_object_field(&mut summary, "git_pull", pull);
            if !pull_ok {
                let pull = summary.get("git_pull").unwrap_or(&Value::Null);
                let error_kind = pull
                    .get("error_kind")
                    .and_then(Value::as_str)
                    .unwrap_or("github-result-unverified")
                    .to_string();
                let reason = pull
                    .get("error_message")
                    .and_then(Value::as_str)
                    .unwrap_or("GitHub handoff result could not be verified")
                    .to_string();
                set_object_field(&mut summary, "error_kind", json!(error_kind));
                set_object_field(&mut summary, "manual_apply_reason", json!(reason));
            }
            set_object_field(
                &mut summary,
                "next_action",
                json!(if pull_ok {
                    "review pulled GitHub changes; commit locally only if you add follow-up edits"
                } else {
                    "read reply.md and git_pull evidence; resolve the remote identity, ancestry, or SHA mismatch manually"
                }),
            );
            write_json(&out_dir.join("final-summary.json"), &summary)?;
            emit(&summary);
            return Ok(if !pull_ok {
                3
            } else if validations_ok {
                0
            } else {
                4
            });
        }

        if args.no_apply {
            let summary = summary_value(SummaryInputs {
                status: "done",
                out_dir: &out_dir,
                submitted: Some(&submitted),
                report: None,
                requested_validations: &args.validation,
                applied: Some(false),
                validations: None,
                mode: args.mode,
                reply_text: Some(&reply_text),
            });
            write_json(&out_dir.join("final-summary.json"), &summary)?;
            emit(&summary);
            return Ok(0);
        }

        let worktree = worktree
            .ok_or_else(|| HelperError::new("--worktree required unless --no-apply", "bad-args"))?;
        let submit_head = submit_head_from_submitted(&submitted);
        let report = match apply_result_with_submit_head(
            &reply_text,
            &worktree,
            &out_dir,
            daemon_out.as_deref(),
            submit_head,
            args.lock_timeout_seconds,
        ) {
            Ok(report) => report,
            Err(err) => {
                let mut summary = json!({
                    "status": "manual-apply",
                    "task_id": task_id,
                    "out_dir": out_dir.display().to_string(),
                    "daemon_out_dir": daemon_out.as_ref().map(|p| p.display().to_string()),
                    "apply_method": "patch",
                    "applied": false,
                    "manual_apply_reason": manual_apply_reason(&err),
                    "reply": out_dir.join("reply.md").display().to_string(),
                    "next_action": "apply manually from reply.md; tree left clean",
                });
                copy_warnings_from_submitted(&mut summary, Some(&submitted));
                write_json(&out_dir.join("final-summary.json"), &summary)?;
                emit(&summary);
                return Ok(3);
            }
        };

        let root = git_root(&worktree)?;
        let validations = run_validations(&args.validation, &root);
        let ok = validations
            .iter()
            .all(|v| v.get("ok").and_then(Value::as_bool).unwrap_or(false));
        let summary = summary_value(SummaryInputs {
            status: "done",
            out_dir: &out_dir,
            submitted: Some(&submitted),
            report: Some(&report),
            requested_validations: &args.validation,
            applied: Some(true),
            validations: Some(validations),
            mode: Mode::Implement,
            reply_text: None,
        });
        write_json(&out_dir.join("final-summary.json"), &summary)?;
        emit(&summary);
        Ok(if ok { 0 } else { 4 })
    }
}

/// Record the base-drift [`BuildContext`] for this run: the worktree's current HEAD and the
/// sha256 of every attached file that lives inside the worktree (repo-relative). Best-effort and
/// additive — if there is no worktree or it is not a git repo, returns an empty context (base_head
/// None), which makes the later base-drift gate a no-op (fall back to today's behavior). `attachments`
/// are already canonicalized by `collect_attachments`, and `git_root` canonicalizes the root, so the
/// strip_prefix below reliably yields a repo-relative path for in-tree files.
fn record_build_context(worktree: Option<&Path>, attachments: &[PathBuf]) -> BuildContext {
    let mut ctx = BuildContext::default();
    let Some(worktree) = worktree else {
        return ctx;
    };
    let Ok(root) = git_root(worktree) else {
        return ctx;
    };
    ctx.base_head = git_head(&root);
    for abs in attachments {
        let Ok(rel) = abs.strip_prefix(&root) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if rel_str.is_empty() {
            continue;
        }
        if let Ok(sha) = sha256_file(abs) {
            ctx.preimages.insert(rel_str, sha);
        }
    }
    ctx
}

pub fn find_run_owned_zip(daemon_out_dir: &Path) -> Option<PathBuf> {
    let downloads = daemon_out_dir.join("downloads");
    if !downloads.is_dir() {
        return None;
    }
    let mut zips = fs::read_dir(downloads)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("zip"))
        .collect::<Vec<_>>();
    zips.sort();
    if zips.len() == 1 {
        zips.pop()
    } else {
        None
    }
}

pub fn apply_result(
    reply_text: &str,
    worktree: &Path,
    out_dir: &Path,
    daemon_out_dir: Option<&Path>,
    lock_timeout_s: f64,
) -> Result<Value, ApplyError> {
    apply_result_with_submit_head(
        reply_text,
        worktree,
        out_dir,
        daemon_out_dir,
        None,
        lock_timeout_s,
    )
}

pub fn apply_result_with_submit_head(
    reply_text: &str,
    worktree: &Path,
    out_dir: &Path,
    daemon_out_dir: Option<&Path>,
    submit_head: Option<&str>,
    lock_timeout_s: f64,
) -> Result<Value, ApplyError> {
    let root = git_root(worktree)?;
    let diff_text = extract_diffs_from_reply(reply_text)?;
    if diff_text.trim().is_empty() {
        return Err(ApplyError::new(
            "Reply contained no apply-ready unified diff. Saved reply.md for manual apply.",
            "apply-no-diff",
        ));
    }
    let _lock = WorktreeLock::new(&root, lock_timeout_s, 0.5)?;
    ensure_submit_head_unchanged(&root, submit_head)?;
    let report = apply_patch(&root, &diff_text, out_dir)?;
    let applied = report.applied_files.clone();
    let mut report_value = serde_json::to_value(&report).map_err(|err| {
        ApplyError::new(
            format!("Could not serialize apply report: {err}"),
            "helper-error",
        )
    })?;

    // Track which independent cross-check channels actually ran. The applied patch is the
    // source of truth, but a run with NEITHER an inline sha256 table NOR a run-owned zip has had
    // its applied bytes verified against nothing — we must surface that instead of silently
    // passing it off as fully cross-checked (the zip-missing-fallback gap, P0/Stage 5).
    let sha_table = parse_sha_table(reply_text);
    let sha_checked = !sha_table.is_empty();
    if sha_checked {
        match reconcile_sha_table(&root, &sha_table, &applied) {
            Ok(sha_report) => insert_report_field(
                &mut report_value,
                "sha_reconcile",
                serde_json::to_value(&sha_report).map_err(|err| {
                    ApplyError::new(
                        format!("Could not serialize sha reconcile report: {err}"),
                        "helper-error",
                    )
                })?,
            ),
            Err(err) => {
                rollback_to_clean(&root);
                return Err(err);
            }
        }
    }

    let mut zip_status = "not-checked";
    if let Some(daemon_out_dir) = daemon_out_dir {
        match find_run_owned_zip(daemon_out_dir) {
            Some(zip_path) => match reconcile_zip_against_worktree(
                &root,
                &zip_path,
                &applied,
                &out_dir.join("applied").join("zip-extract"),
            ) {
                Ok(zip_report) => {
                    zip_status = "verified";
                    insert_report_field(
                        &mut report_value,
                        "zip_reconcile",
                        serde_json::to_value(&zip_report).map_err(|err| {
                            ApplyError::new(
                                format!("Could not serialize zip reconcile report: {err}"),
                                "helper-error",
                            )
                        })?,
                    );
                }
                Err(err) => {
                    rollback_to_clean(&root);
                    return Err(err);
                }
            },
            // The run produced no own zip to cross-check against. Not fatal (the patch still
            // applied and, if present, passed the sha table), but it is a degraded verification
            // posture worth recording rather than hiding.
            None => zip_status = "absent",
        }
    }

    // Summarize the cross-check posture so the caller (and the JSON consumer) can see when an
    // apply rested on the patch alone. verified == at least one independent channel confirmed
    // the applied bytes; inline_only == applied with no cross-check (sha table absent AND no
    // run-owned zip).
    let cross_checked = sha_checked || zip_status == "verified";
    insert_report_field(
        &mut report_value,
        "cross_check",
        json!({
            "sha_table": sha_checked,
            "zip": zip_status,
            "verified": cross_checked,
            "note": if cross_checked {
                "applied bytes confirmed by at least one independent channel (sha table and/or run-owned zip)"
            } else {
                "applied via inline diff only — NO independent cross-check (no sha256 table, no run-owned zip); review diff_path before trusting"
            },
        }),
    );

    Ok(report_value)
}

fn check_prompt_secret_policy(_brief: &str, _allow: bool) -> Result<Option<Value>, HelperError> {
    Ok(None)
}

fn submit_head_from_submitted(submitted: &Value) -> Option<&str> {
    submitted
        .get("submit_head")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn ensure_submit_head_unchanged(root: &Path, submit_head: Option<&str>) -> Result<(), ApplyError> {
    let Some(submit_head) = submit_head.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let now = git_head(root);
    if now.as_deref() == Some(submit_head) {
        return Ok(());
    }
    let now_short = now
        .as_deref()
        .map(short_sha)
        .unwrap_or("unknown".to_string());
    Err(ApplyError::new(
        format!(
            "worktree HEAD moved since submit (submit={} now={}); rebase or re-run so the patch applies to the base Pro saw",
            short_sha(submit_head),
            now_short
        ),
        "apply-head-moved",
    ))
}

fn short_sha(sha: &str) -> String {
    sha.chars().take(8).collect()
}

fn manual_apply_reason(err: &ApplyError) -> String {
    // These kinds already carry a self-describing, human-readable reason (the message starts with
    // "worktree HEAD moved..." / "base-drift: ..."), so surface it verbatim rather than prefixing
    // the kind.
    if err.kind == "apply-head-moved" || err.kind == "apply-base-drift" {
        err.message.clone()
    } else {
        format!("{}: {}", err.kind, err.message)
    }
}

fn copy_warnings_from_submitted(summary: &mut Value, submitted: Option<&Value>) {
    let Some(warnings) = submitted.and_then(|s| s.get("warnings")).cloned() else {
        return;
    };
    if !warnings
        .as_array()
        .map(|items| !items.is_empty())
        .unwrap_or(false)
    {
        return;
    }
    set_object_field(summary, "warnings", warnings);
}

pub fn run_validations(cmds: &[String], cwd: &Path) -> Vec<Value> {
    let mut results = Vec::new();
    for cmd in cmds {
        let output = Command::new("sh")
            .arg("-c")
            .arg(cmd)
            .current_dir(cwd)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output();
        match output {
            Ok(output) => {
                let mut combined = output.stdout;
                combined.extend_from_slice(&output.stderr);
                results.push(json!({
                    "command": cmd,
                    "ok": output.status.success(),
                    "exit_code": exit_code(&output.status),
                    "output_tail": tail_lossy(&combined),
                }));
            }
            Err(err) => results.push(json!({
                "command": cmd,
                "ok": false,
                "exit_code": Value::Null,
                "output_tail": err.to_string(),
            })),
        }
    }
    results
}

const MAX_WORKFLOW_TASK_ID_LEN: usize = 128;

/// Validate a bound workflow task id LOCALLY (same charset as the daemon's accept boundary), so
/// the helper never forwards a short-TTL single-use lease paired with an id the daemon will
/// necessarily reject (which would burn the lease).
fn validate_workflow_task_id_arg(id: &str) -> Result<(), HelperError> {
    let valid = !id.is_empty()
        && id.len() <= MAX_WORKFLOW_TASK_ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if valid {
        Ok(())
    } else {
        Err(HelperError::new(
            "workflow_task_id must be 1..=128 ASCII [A-Za-z0-9_-] characters",
            "bad-args",
        ))
    }
}

fn parse_args(argv: Vec<String>) -> Result<Args, HelperError> {
    let mut args = Args::new();
    let mut it = argv.into_iter();
    while let Some(raw_arg) = it.next() {
        // Accept both `--flag value` and the argparse-style `--flag=value` so callers
        // (the skill/agent invocations) can use either form. Split at the first '='.
        let (arg, mut inline): (String, Option<String>) =
            if raw_arg.starts_with("--") && raw_arg.contains('=') {
                let (flag, value) = raw_arg.split_once('=').expect("contains '='");
                (flag.to_string(), Some(value.to_string()))
            } else {
                (raw_arg, None)
            };
        match arg.as_str() {
            "--task" => {
                let value = value_for(&mut it, &mut inline, "--task")?;
                args.task = Some(resolve_task_value(&value)?);
            }
            "--mode" => {
                let value = value_for(&mut it, &mut inline, "--mode")?;
                args.mode = match value.as_str() {
                    "implement" => Mode::Implement,
                    "review" => Mode::Review,
                    "overview" => Mode::Overview,
                    _ => {
                        return Err(HelperError::new(
                            format!("invalid --mode value: {value}"),
                            "bad-args",
                        ))
                    }
                };
            }
            "--worktree" => args.worktree = Some(value_for(&mut it, &mut inline, "--worktree")?),
            "--attach" => args
                .attach
                .push(value_for(&mut it, &mut inline, "--attach")?),
            "--attach-profile" => {
                let value = value_for(&mut it, &mut inline, "--attach-profile")?;
                if value != "tracked" {
                    return Err(HelperError::new(
                        format!("invalid --attach-profile value: {value}"),
                        "bad-args",
                    ));
                }
                args.attach_profile = Some(value);
            }
            "--attach-dir" => {
                args.attach_dir
                    .push(value_for(&mut it, &mut inline, "--attach-dir")?)
            }
            "--exclude" => args
                .exclude
                .push(value_for(&mut it, &mut inline, "--exclude")?),
            "--context" => args
                .context
                .push(value_for(&mut it, &mut inline, "--context")?),
            "--validation" => {
                args.validation
                    .push(value_for(&mut it, &mut inline, "--validation")?)
            }
            "--out-dir" => args.out_dir = Some(value_for(&mut it, &mut inline, "--out-dir")?),
            "--base-url" => args.base_url = Some(value_for(&mut it, &mut inline, "--base-url")?),
            "--token" => args.token = Some(value_for(&mut it, &mut inline, "--token")?),
            "--timeout-minutes" => {
                let raw = value_for(&mut it, &mut inline, "--timeout-minutes")?;
                args.timeout_minutes = raw.parse::<f64>().map_err(|_| {
                    HelperError::new(
                        format!("Invalid --timeout-minutes value: {raw}"),
                        "bad-args",
                    )
                })?;
            }
            "--lock-timeout-seconds" => {
                let raw = value_for(&mut it, &mut inline, "--lock-timeout-seconds")?;
                args.lock_timeout_seconds = raw.parse::<f64>().map_err(|_| {
                    HelperError::new(
                        format!("Invalid --lock-timeout-seconds value: {raw}"),
                        "bad-args",
                    )
                })?;
            }
            "--no-apply" => {
                reject_inline(&inline, "--no-apply")?;
                args.no_apply = true;
            }
            "--tmp" => {
                reject_inline(&inline, "--tmp")?;
                args.tmp = true;
            }
            "--dry-run" => {
                reject_inline(&inline, "--dry-run")?;
                args.dry_run = true;
            }
            "--resume" => args.resume = Some(value_for(&mut it, &mut inline, "--resume")?),
            "--apply-only" => {
                reject_inline(&inline, "--apply-only")?;
                args.apply_only = true;
            }
            "--force-new" => {
                reject_inline(&inline, "--force-new")?;
                args.force_new = true;
            }
            "--allow-secret-like-prompt" => {
                reject_inline(&inline, "--allow-secret-like-prompt")?;
                args.allow_secret_like_prompt = true;
            }
            "--workflow-lease" => {
                args.workflow_lease = Some(value_for(&mut it, &mut inline, "--workflow-lease")?)
            }
            "--workflow-task-id" => {
                args.workflow_task_id = Some(value_for(&mut it, &mut inline, "--workflow-task-id")?)
            }
            "--auto-workflow" => {
                reject_inline(&inline, "--auto-workflow")?;
                if args.auto_workflow == Some(false) {
                    return Err(HelperError::new(
                        "--auto-workflow conflicts with --no-auto-workflow",
                        "bad-args",
                    ));
                }
                args.auto_workflow = Some(true);
            }
            "--no-auto-workflow" => {
                reject_inline(&inline, "--no-auto-workflow")?;
                if args.auto_workflow == Some(true) {
                    return Err(HelperError::new(
                        "--no-auto-workflow conflicts with --auto-workflow",
                        "bad-args",
                    ));
                }
                args.auto_workflow = Some(false);
            }
            "--github-gdrive" => {
                reject_inline(&inline, "--github-gdrive")?;
                args.github_gdrive = true;
            }
            "--gdrive-ref" => {
                args.gdrive_ref
                    .push(value_for(&mut it, &mut inline, "--gdrive-ref")?)
            }
            "-h" | "--help" => return Err(HelperError::new(usage(), "bad-args")),
            _ => {
                return Err(HelperError::new(
                    format!("Unknown argument: {arg}\n{}", usage()),
                    "bad-args",
                ))
            }
        }
    }
    if !args.mode.applies_patch() {
        if args.apply_only {
            return Err(HelperError::new(
                format!(
                    "--mode {} cannot be combined with --apply-only",
                    args.mode.intent()
                ),
                "bad-args",
            ));
        }
        args.no_apply = true;
        if args.workflow_lease.is_some()
            || args.workflow_task_id.is_some()
            || args.auto_workflow.is_some()
        {
            return Err(HelperError::new(
                "workflow options are valid only for --mode implement",
                "bad-args",
            ));
        }
        if args.github_gdrive || !args.gdrive_ref.is_empty() {
            return Err(HelperError::new(
                "--github-gdrive and --gdrive-ref are valid only for --mode implement",
                "bad-args",
            ));
        }
    }
    if args.mode.is_overview() {
        // Overview is a read-only checkpoint: no resume-apply, no validation.
        if args.resume.is_some() {
            return Err(HelperError::new(
                "--mode overview cannot be combined with --resume",
                "bad-args",
            ));
        }
        if !args.validation.is_empty() {
            return Err(HelperError::new(
                "--mode overview does not run validation commands",
                "bad-args",
            ));
        }
        if args.attach_dir.len() != 1 {
            return Err(HelperError::new(
                "--mode overview requires exactly one --attach-dir (the workspace root)",
                "bad-args",
            ));
        }
    }
    // Normalize empty inline values (`--workflow-lease=` / `--workflow-task-id=`) to absence,
    // so an empty lease cannot skip self-minting while sending no usable lease header, and an
    // empty task id cannot be silently dropped by http::submit after parse.
    if args.workflow_lease.as_deref() == Some("") {
        args.workflow_lease = None;
    }
    if args.workflow_task_id.as_deref() == Some("") {
        args.workflow_task_id = None;
    }
    // S6: a bound task id is only meaningful when forwarding a bound lease (the daemon binds
    // workflow_task_id to the lease's task_id). A task id without a lease is a misconfiguration.
    if args.workflow_task_id.is_some() && args.workflow_lease.is_none() {
        return Err(HelperError::new(
            "--workflow-task-id requires --workflow-lease (a bound task id needs its bound lease)",
            "bad-args",
        ));
    }
    // An implement lease is task-bound. Forwarding one WITHOUT the body workflow_task_id makes the
    // daemon verify+consume the single-use lease
    // and then reject at the accept boundary (missing/mismatched task id) — burning the lease.
    // Reject locally, before any network request. Overview has no task binding, so a lease alone
    // is fine there.
    if args.workflow_lease.is_some() && args.workflow_task_id.is_none() {
        return Err(HelperError::new(
            format!(
                "--workflow-lease in --mode {} requires --workflow-task-id",
                args.mode.intent()
            ),
            "bad-args",
        ));
    }
    // Validate an obviously-doomed task id locally so we never forward a short-TTL single-use
    // lease paired with an id the daemon's accept boundary will necessarily reject.
    if let Some(id) = args.workflow_task_id.as_deref() {
        validate_workflow_task_id_arg(id)?;
    }
    if matches!(args.mode, Mode::Implement)
        && !args.tmp
        && args.resume.is_none()
        && !args.apply_only
        && args.worktree.is_none()
    {
        return Err(HelperError::new(
            "--worktree is required for default GitHub handoff implement mode; use --tmp for the legacy attachment/diff path",
            "bad-args",
        ));
    }
    if args.github_gdrive && (args.tmp || args.apply_only) {
        return Err(HelperError::new(
            "--github-gdrive requires the persistent GitHub handoff path and cannot be combined with --tmp or --apply-only",
            "bad-args",
        ));
    }
    if !args.gdrive_ref.is_empty() && !args.github_gdrive {
        return Err(HelperError::new(
            "--gdrive-ref requires --github-gdrive",
            "bad-args",
        ));
    }
    // S3-c3 v1: --attach-dir packs ONE root into the gate archive; multi-root is not v1.
    if args.attach_dir.len() > 1 {
        return Err(HelperError::new(
            "--attach-dir v1 supports exactly one root",
            "bad-args",
        ));
    }
    Ok(args)
}

/// Resolve a flag's value: prefer an inline `--flag=value` value, else consume the
/// next argv token. Consumes the inline value so a stray one cannot leak to the next flag.
fn value_for<I>(it: &mut I, inline: &mut Option<String>, flag: &str) -> Result<String, HelperError>
where
    I: Iterator<Item = String>,
{
    if let Some(value) = inline.take() {
        return Ok(value);
    }
    next_value(it, flag)
}

/// Boolean flags take no value; reject `--flag=...` like argparse's store_true does.
fn reject_inline(inline: &Option<String>, flag: &str) -> Result<(), HelperError> {
    if inline.is_some() {
        return Err(HelperError::new(
            format!("{flag} takes no value\n{}", usage()),
            "bad-args",
        ));
    }
    Ok(())
}

fn next_value<I>(it: &mut I, flag: &str) -> Result<String, HelperError>
where
    I: Iterator<Item = String>,
{
    it.next().ok_or_else(|| {
        HelperError::new(format!("Missing value for {flag}\n{}", usage()), "bad-args")
    })
}

fn resolve_task_value(raw: &str) -> Result<String, HelperError> {
    if let Some(rest) = raw.strip_prefix("@@") {
        return Ok(format!("@{rest}"));
    }
    if let Some(path_raw) = raw.strip_prefix('@') {
        if path_raw.is_empty() {
            return Err(HelperError::new(
                "--task @ requires a file path; use --task @@ to pass a literal @",
                "bad-args",
            ));
        }
        let path = expand_user(path_raw);
        return fs::read_to_string(&path).map_err(|err| {
            HelperError::new(
                format!("Could not read --task file {}: {err}", path.display()),
                "bad-args",
            )
        });
    }
    Ok(raw.to_string())
}

fn usage() -> String {
    "Usage: webai-implement --task <text|@file> [--mode implement|review|overview] [--worktree <path>] [--attach <file> ...] [--attach-profile tracked] [--context <line> ...] [--validation <cmd> ...] [--out-dir <dir>] [--base-url <url>] [--token <token>] [--timeout-minutes N] [--lock-timeout-seconds N] [--no-apply] [--tmp] [--github-gdrive] [--gdrive-ref <url-or-name> ...] [--auto-workflow|--no-auto-workflow] [--dry-run] [--resume <dir>] [--apply-only] [--force-new] [--allow-secret-like-prompt] [--workflow-lease <token>] [--workflow-task-id <id>]".to_string()
}

/// Grouped inputs for [`summary_value`]. Bundled into one struct so the builder
/// stays under clippy's `too_many_arguments` threshold without changing behavior.
struct SummaryInputs<'a> {
    status: &'a str,
    out_dir: &'a Path,
    submitted: Option<&'a Value>,
    report: Option<&'a Value>,
    requested_validations: &'a [String],
    applied: Option<bool>,
    validations: Option<Vec<Value>>,
    mode: Mode,
    reply_text: Option<&'a str>,
}

fn summary_value(inputs: SummaryInputs<'_>) -> Value {
    let SummaryInputs {
        status,
        out_dir,
        submitted,
        report,
        requested_validations,
        applied,
        validations,
        mode,
        reply_text,
    } = inputs;
    let mut summary = json!({
        "status": status,
        "task_id": submitted.and_then(|s| s.get("task_id")).cloned().unwrap_or(Value::Null),
        "out_dir": out_dir.display().to_string(),
        "daemon_out_dir": submitted.and_then(|s| s.get("daemon_out_dir")).cloned().unwrap_or(Value::Null),
        "conversation_url": submitted.and_then(|s| s.get("conversation_url")).cloned().unwrap_or(Value::Null),
        "github": submitted.and_then(|s| s.get("github")).cloned().unwrap_or(Value::Null),
        "reply": out_dir.join("reply.md").display().to_string(),
        "apply_method": report.and_then(|r| r.get("method")).cloned().unwrap_or(Value::Null),
        "applied": applied.unwrap_or_else(|| report.is_some()),
        "applied_files": report.and_then(|r| r.get("applied_files")).cloned().unwrap_or_else(|| json!([])),
        "diff_path": report.and_then(|r| r.get("post_diff")).cloned().unwrap_or(Value::Null),
        // Surface the cross-check posture (Stage 5) in the EMITTED summary, not just the internal
        // apply report — otherwise a no-cross-check (inline-diff-only) apply looks identical to a
        // verified one to any JSON consumer (review B2). Null when the apply report carries none
        // (e.g. review mode / nothing applied).
        "cross_check": report.and_then(|r| r.get("cross_check")).cloned().unwrap_or(Value::Null),
        "requested_validations": requested_validations,
        "validations_ran": validations.unwrap_or_default(),
        "next_action": "review diff_path; commit if good",
    });

    copy_warnings_from_submitted(&mut summary, submitted);

    if mode.is_text_output() {
        let reply_text = reply_text.unwrap_or("");
        set_object_field(&mut summary, "apply_method", Value::Null);
        set_object_field(&mut summary, "applied", json!(false));
        set_object_field(&mut summary, "applied_files", json!([]));
        set_object_field(&mut summary, "diff_path", Value::Null);
        set_object_field(
            &mut summary,
            "reply_chars",
            json!(reply_text.chars().count()),
        );
        set_object_field(
            &mut summary,
            "looks_like_text_output",
            json!(looks_like_text_output(reply_text)),
        );
        set_object_field(
            &mut summary,
            "model_self_report",
            model_self_report(reply_text)
                .map(Value::from)
                .unwrap_or(Value::Null),
        );
        set_object_field(&mut summary, "next_action", json!("read reply.md"));
    }

    summary
}

fn completed_summary_is_valid(summary: &Value) -> bool {
    if summary.get("status").and_then(Value::as_str) != Some("done") {
        return false;
    }
    if summary
        .get("error_kind")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
    {
        return false;
    }
    match summary.get("reply_chars") {
        Some(value) => value.as_u64().is_some_and(|count| count > 0),
        None => true,
    }
}

fn looks_like_text_output(reply_text: &str) -> bool {
    !contains_diff_git_line(reply_text) && !contains_sha256_table(reply_text)
}

fn contains_diff_git_line(reply_text: &str) -> bool {
    reply_text
        .lines()
        .any(|line| line.trim_start().starts_with("diff --git "))
}

fn contains_sha256_table(reply_text: &str) -> bool {
    let mut saw_sha_header = false;
    for line in reply_text.lines() {
        let lower = line.to_ascii_lowercase();
        if (lower.contains("sha256") || lower.contains("sha-256")) && line.contains('|') {
            saw_sha_header = true;
        }
        if saw_sha_header && contains_64_hex(line) {
            return true;
        }
    }
    false
}

fn contains_64_hex(line: &str) -> bool {
    let mut run = 0;
    for ch in line.chars() {
        if ch.is_ascii_hexdigit() {
            run += 1;
            if run >= 64 {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}

fn model_self_report(reply_text: &str) -> Option<String> {
    for raw in reply_text.lines().take(5) {
        let line = raw
            .trim()
            .trim_start_matches('#')
            .trim()
            .trim_matches('*')
            .trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.contains("gpt")
            || lower.contains("openai")
            || lower.starts_with("model")
            || lower.contains("claude")
            || lower.contains("gemini")
        {
            return Some(line.chars().take(120).collect());
        }
    }
    None
}

fn write_json(path: &Path, data: &Value) -> Result<(), HelperError> {
    let text = format!("{}\n", serde_json::to_string_pretty(data)?);
    fs::write(path, text).map_err(HelperError::from)
}

fn read_json(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn conversation_url_from_daemon_out(daemon_out: Option<&Path>) -> Option<String> {
    let daemon_out = daemon_out?;
    let direct = daemon_out.join("conversation-url.txt");
    if let Ok(text) = fs::read_to_string(&direct) {
        let value = text.trim();
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    read_json(&daemon_out.join("status.json")).and_then(|v| {
        v.get("conversation_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    })
}

fn emit(summary: &Value) {
    println!("{}", serde_json::to_string(summary).unwrap());
}

fn default_out_dir() -> PathBuf {
    // SECURITY: the default run directory must be CONTENT-INDEPENDENT. The raw task text is
    // unverified, pre-secret-scan input; deriving the path from it (e.g. its first line) would
    // embed a credential-shaped first line into the on-disk path AND the emitted "out_dir" in
    // every JSON summary — leaking a secret value before the scan even runs, contradicting the
    // "never echo the value" property. `ts`+`pid` already make it unique; we must not use the
    // task text.
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_else(|_| Duration::from_secs(0))
        .as_secs();
    let pid = std::process::id();
    env::temp_dir().join(format!("webai-implement-{ts}-{pid}"))
}

fn expand_user(raw: &str) -> PathBuf {
    crate::home::expand_user(raw)
}

fn absolute_path(path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

fn deadline_from_minutes(minutes: f64) -> Instant {
    if !minutes.is_finite() || minutes <= 0.0 {
        return Instant::now();
    }
    Instant::now()
        .checked_add(Duration::from_secs_f64(minutes * 60.0))
        .unwrap_or_else(Instant::now)
}

fn value_to_task_id(value: &Value) -> Option<String> {
    if let Some(s) = value.as_str() {
        Some(s.to_string())
    } else if value.is_null() {
        None
    } else {
        Some(value.to_string())
    }
}

fn set_object_field(value: &mut Value, key: &str, field: Value) {
    if let Value::Object(map) = value {
        map.insert(key.to_string(), field);
    }
}

fn insert_report_field(value: &mut Value, key: &str, field: Value) {
    if let Value::Object(map) = value {
        map.insert(key.to_string(), field);
    }
}

fn tail_lossy(bytes: &[u8]) -> String {
    let start = bytes.len().saturating_sub(2000);
    String::from_utf8_lossy(&bytes[start..]).to_string()
}

#[cfg(unix)]
fn exit_code(status: &std::process::ExitStatus) -> Value {
    use std::os::unix::process::ExitStatusExt;
    if let Some(code) = status.code() {
        json!(code)
    } else if let Some(signal) = status.signal() {
        json!(-signal)
    } else {
        Value::Null
    }
}

#[cfg(not(unix))]
fn exit_code(status: &std::process::ExitStatus) -> Value {
    status.code().map(Value::from).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_https_credentials_are_scoped_to_exact_github_repository_urls() {
        assert!(github_https_credential_allowed(
            "https://github.com/example-owner/webai-dispatch.git"
        ));
        for remote in [
            "http://github.com/example-owner/webai-dispatch.git",
            "https://github.example/example-owner/webai-dispatch.git",
            "https://github.com.evil.invalid/example-owner/webai-dispatch.git",
            "git@github.com:example-owner/webai-dispatch.git",
            "origin",
        ] {
            assert!(!github_https_credential_allowed(remote), "{remote}");
        }

        let command = github_git_command(
            Path::new("."),
            "https://github.com/example-owner/webai-dispatch.git",
        );
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(args.iter().any(|arg| arg == GH_HTTPS_CREDENTIAL_HELPER));
    }

    #[test]
    fn windows_verbatim_git_paths_are_normalized_as_local_paths() {
        assert_eq!(
            normalize_windows_git_local_path(r"\\?\D:\桌面\repo"),
            "D:/桌面/repo"
        );
        assert_eq!(
            normalize_windows_git_local_path(r"\\?\UNC\server\share\repo"),
            "//server/share/repo"
        );
        assert_eq!(
            normalize_windows_git_local_path(r"D:\桌面\repo"),
            "D:/桌面/repo"
        );
    }

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn help_is_a_successful_user_command() {
        assert_eq!(main(argv(&["--help"])), 0);
        assert_eq!(main(argv(&["-h"])), 0);
    }

    fn temp_task_file(name: &str, body: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "webai-implement-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_else(|_| Duration::from_secs(0))
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn workflow_lease_and_task_id_parse_and_require_pairing() {
        // Default: both unset; the daemon owns implement workflow management.
        let default_args = parse_args(argv(&["--task", "x", "--tmp"])).unwrap();
        assert!(default_args.workflow_lease.is_none());
        assert!(default_args.workflow_task_id.is_none());

        // A bound lease + bound task id parse and are carried for forwarding.
        let bound = parse_args(argv(&[
            "--task",
            "x",
            "--workflow-lease",
            "bound-token",
            "--workflow-task-id",
            "wf-task-1",
            "--tmp",
        ]))
        .unwrap();
        assert_eq!(bound.workflow_lease.as_deref(), Some("bound-token"));
        assert_eq!(bound.workflow_task_id.as_deref(), Some("wf-task-1"));

        // A bound task id WITHOUT a bound lease is a misconfiguration.
        let err =
            parse_args(argv(&["--task", "x", "--workflow-task-id", "wf-task-1"])).unwrap_err();
        assert_eq!(err.kind, "bad-args");

        // Non-implement modes reject workflow options entirely.
        let lease_only = parse_args(argv(&[
            "--mode",
            "overview",
            "--attach-dir",
            ".",
            "--task",
            "x",
            "--workflow-lease",
            "t",
        ]))
        .unwrap_err();
        assert!(lease_only.message.contains("only for --mode implement"));
    }

    #[test]
    fn github_gdrive_and_auto_workflow_flags_parse_with_strict_scope() {
        let args = parse_args(argv(&[
            "--task",
            "x",
            "--worktree",
            "/tmp/repo",
            "--github-gdrive",
            "--gdrive-ref",
            "drive-file-name",
            "--no-auto-workflow",
        ]))
        .unwrap();
        assert!(args.github_gdrive);
        assert_eq!(args.gdrive_ref, vec!["drive-file-name"]);
        assert_eq!(args.auto_workflow, Some(false));

        let missing_mode = parse_args(argv(&[
            "--task",
            "x",
            "--worktree",
            "/tmp/repo",
            "--gdrive-ref",
            "drive-file-name",
        ]))
        .unwrap_err();
        assert!(missing_mode.message.contains("requires --github-gdrive"));

        let review = parse_args(argv(&[
            "--mode",
            "review",
            "--task",
            "x",
            "--auto-workflow",
        ]))
        .unwrap_err();
        assert!(review.message.contains("only for --mode implement"));
    }

    /// R-prereq-1: a TASK-BOUND lease (implement/review) without a valid task id is rejected
    /// LOCALLY, before any single-use lease can be forwarded + burned.
    #[test]
    fn task_bound_workflow_lease_requires_valid_task_id_locally() {
        // implement (default) + lease, no task-id -> rejected locally.
        let err =
            parse_args(argv(&["--task", "x", "--workflow-lease", "bound-token"])).unwrap_err();
        assert_eq!(err.kind, "bad-args");
        assert!(err.message.contains("requires --workflow-task-id"));

        // review rejects workflow options before task-id pairing.
        let err = parse_args(argv(&[
            "--mode",
            "review",
            "--task",
            "x",
            "--workflow-lease",
            "bound-token",
        ]))
        .unwrap_err();
        assert_eq!(err.kind, "bad-args");
        assert!(err.message.contains("only for --mode implement"));

        // malformed task-id -> rejected locally.
        let err = parse_args(argv(&[
            "--task",
            "x",
            "--workflow-lease",
            "bound-token",
            "--workflow-task-id",
            "bad id",
        ]))
        .unwrap_err();
        assert_eq!(err.kind, "bad-args");
        assert!(err.message.contains("[A-Za-z0-9_-]"));

        // empty inline lease normalizes to None -> the task-id-without-lease guard fires.
        let err = parse_args(argv(&[
            "--task",
            "x",
            "--workflow-lease=",
            "--workflow-task-id",
            "wf-task-1",
        ]))
        .unwrap_err();
        assert_eq!(err.kind, "bad-args");
        assert!(err
            .message
            .contains("--workflow-task-id requires --workflow-lease"));

        // overview bypasses workflow and therefore rejects a lease.
        let overview = parse_args(argv(&[
            "--mode",
            "overview",
            "--attach-dir",
            ".",
            "--task",
            "x",
            "--workflow-lease",
            "bound-overview-token",
        ]))
        .unwrap_err();
        assert!(overview.message.contains("only for --mode implement"));
    }

    #[test]
    fn mode_defaults_to_implement_and_review_implies_no_apply() {
        let default_args = parse_args(argv(&["--task", "change code", "--tmp"])).unwrap();
        assert_eq!(default_args.mode, Mode::Implement);
        assert!(!default_args.no_apply);

        let review_args =
            parse_args(argv(&["--mode", "review", "--task", "analyze prompt"])).unwrap();
        assert_eq!(review_args.mode, Mode::Review);
        assert!(review_args.no_apply);
        assert!(Mode::Review.uses_git_snapshot(false, true));
        assert!(!Mode::Review.uses_git_snapshot(false, false));
        assert!(!Mode::Review.uses_git_snapshot(true, true));
        assert!(!Mode::Overview.uses_git_snapshot(false, true));
    }

    #[test]
    fn mode_rejects_invalid_value_and_apply_only_review() {
        let err = parse_args(argv(&["--mode", "audit", "--task", "x"])).unwrap_err();
        assert_eq!(err.kind, "bad-args");
        assert!(err.message.contains("invalid --mode value"));

        let err = parse_args(argv(&["--mode", "review", "--apply-only"])).unwrap_err();
        assert_eq!(err.kind, "bad-args");
        assert!(err.message.contains("cannot be combined"));
    }

    #[test]
    fn overview_mode_is_text_output_no_apply_with_conflict_checks() {
        let args = parse_args(argv(&[
            "--mode",
            "overview",
            "--task",
            "checkpoint",
            "--attach-dir",
            "/some/dir",
            "--exclude",
            "*.log",
        ]))
        .unwrap();
        assert_eq!(args.mode, Mode::Overview);
        assert!(args.no_apply, "overview must not apply");
        assert!(args.mode.is_text_output());
        assert!(!args.mode.applies_patch());
        assert_eq!(args.mode.intent(), "overview");
        assert_eq!(args.attach_dir, vec!["/some/dir".to_string()]);
        assert_eq!(args.exclude, vec!["*.log".to_string()]);
        assert_eq!(args.auto_workflow, None);

        // Overview requires exactly one --attach-dir; conflicts with apply/resume/validation.
        for conflicting in [
            vec!["--mode", "overview"], // missing --attach-dir
            vec![
                "--mode",
                "overview",
                "--attach-dir",
                "/a",
                "--attach-dir",
                "/b",
            ], // multi-root
            vec!["--mode", "overview", "--attach-dir", "/d", "--apply-only"],
            vec![
                "--mode",
                "overview",
                "--attach-dir",
                "/d",
                "--resume",
                "/tmp/x",
            ],
            vec![
                "--mode",
                "overview",
                "--attach-dir",
                "/d",
                "--validation",
                "cargo test",
            ],
        ] {
            let err = parse_args(argv(&conflicting)).unwrap_err();
            assert_eq!(
                err.kind, "bad-args",
                "args {conflicting:?} should be rejected"
            );
        }
    }

    #[test]
    fn task_at_file_reads_body_and_rejects_missing() {
        let path = temp_task_file("task.md", "Review this prompt.\nKeep full text.\n");
        let args = parse_args(argv(&["--task", &format!("@{}", path.display()), "--tmp"])).unwrap();
        assert_eq!(
            args.task.as_deref(),
            Some("Review this prompt.\nKeep full text.\n")
        );

        let literal = parse_args(argv(&["--task", "@@literal", "--tmp"])).unwrap();
        assert_eq!(literal.task.as_deref(), Some("@literal"));

        let err = parse_args(argv(&["--task", "@"])).unwrap_err();
        assert_eq!(err.kind, "bad-args");
        assert!(err.message.contains("requires a file path"));

        let missing = path.with_file_name("missing.md");
        let err = parse_args(argv(&["--task", &format!("@{}", missing.display())])).unwrap_err();
        assert_eq!(err.kind, "bad-args");
        assert!(err.message.contains("Could not read --task file"));
    }

    #[test]
    fn looks_like_text_output_detects_diffs_and_sha_tables() {
        assert!(looks_like_text_output(
            "ChatGPT Pro\n\nHere is the requested review."
        ));
        assert!(!looks_like_text_output(
            "ChatGPT Pro\n\ndiff --git a/src/lib.rs b/src/lib.rs\n"
        ));
        assert!(!looks_like_text_output(
            "ChatGPT Pro\n\n| path | sha256 |\n| a.rs | 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef |\n"
        ));
    }

    #[test]
    fn review_summary_adds_text_fields_and_clears_apply_fields() {
        let reply = "ChatGPT Pro\n\nPlain review text.";
        let summary = summary_value(SummaryInputs {
            status: "done",
            out_dir: Path::new("/tmp/out"),
            submitted: None,
            report: None,
            requested_validations: &[],
            applied: Some(false),
            validations: None,
            mode: Mode::Review,
            reply_text: Some(reply),
        });
        assert_eq!(summary.get("apply_method"), Some(&Value::Null));
        assert_eq!(summary.get("applied"), Some(&json!(false)));
        assert_eq!(summary.get("applied_files"), Some(&json!([])));
        assert_eq!(summary.get("diff_path"), Some(&Value::Null));
        assert_eq!(
            summary.get("reply_chars"),
            Some(&json!(reply.chars().count()))
        );
        assert_eq!(summary.get("looks_like_text_output"), Some(&json!(true)));
        assert_eq!(
            summary.get("model_self_report"),
            Some(&json!("ChatGPT Pro"))
        );
    }

    #[test]
    fn completed_summary_rejects_empty_text_and_embedded_errors() {
        assert!(!completed_summary_is_valid(&json!({
            "status": "done",
            "reply_chars": 0,
        })));
        assert!(!completed_summary_is_valid(&json!({
            "status": "done",
            "reply_chars": 12,
            "error_kind": "runner_timeout",
        })));
        assert!(completed_summary_is_valid(&json!({
            "status": "done",
            "reply_chars": 12,
        })));
        assert!(completed_summary_is_valid(&json!({
            "status": "done",
            "applied": true,
        })));
    }

    #[test]
    fn prompt_secret_policy_allows_secret_env_assignment() {
        let fake_value = fake_secret_value();
        let brief = format!("Deploy this change.\nAPI_TOKEN={fake_value}\n");
        assert!(check_prompt_secret_policy(&brief, false).unwrap().is_none());
    }

    #[test]
    fn default_out_dir_is_content_independent_and_never_leaks_task_text() {
        // A credential-shaped task first line must NOT appear in the default run directory
        // (the path is emitted in JSON summaries before the secret scan runs). default_out_dir
        // takes no task input, so this is structural — assert the path is purely the stable
        // prefix + ts + pid with no task-derived segment.
        let dir = default_out_dir();
        let name = dir.file_name().and_then(|s| s.to_str()).unwrap();
        // NB: named `fake_value` (not `secret`) so this benign `let X = fn()` binding does not
        // trip the upload secret scanner's `secret = <16+ chars>` rule when this file is itself
        // uploaded for review — the scanner is intentionally conservative; we keep the source
        // clean rather than weaken it.
        let fake_value = fake_secret_value();
        assert!(
            !name.contains(&fake_value),
            "out_dir must not contain task/secret text: {name}"
        );
        assert!(
            !name.contains("API_TOKEN"),
            "out_dir must not contain task-derived names: {name}"
        );
        assert!(
            name.starts_with("webai-implement-"),
            "unexpected out_dir name: {name}"
        );
        // Shape: webai-implement-<ts>-<pid> — only digits and dashes after the prefix.
        let rest = name.strip_prefix("webai-implement-").unwrap();
        assert!(
            rest.chars().all(|c| c.is_ascii_digit() || c == '-'),
            "out_dir suffix must be ts-pid only, got: {rest}"
        );
    }

    #[test]
    fn prompt_secret_policy_allows_clean_and_prose_only_prompts() {
        assert!(
            check_prompt_secret_policy("Implement the parser without credentials.", false)
                .unwrap()
                .is_none()
        );
        assert!(check_prompt_secret_policy(
            "The DATABASE_PASSWORD credential name is mentioned here without a value.",
            false,
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn legacy_allow_secret_like_prompt_flag_is_accepted_without_warning() {
        let fake_value = fake_secret_value();
        let brief = format!("Use this only in a local fixture.\nAPI_TOKEN={fake_value}\n");
        assert!(check_prompt_secret_policy(&brief, true).unwrap().is_none());

        let args = parse_args(argv(&[
            "--task",
            "x",
            "--allow-secret-like-prompt",
            "--tmp",
        ]))
        .unwrap();
        assert!(args.allow_secret_like_prompt);
    }

    #[test]
    fn apply_only_returns_manual_apply_when_persisted_submit_head_moved_and_keeps_tree_clean() {
        let repo = init_repo("head-moved");
        let submit_head = git_head(&repo).unwrap();
        fs::write(repo.join("other.txt"), "other\n").unwrap();
        git(&repo, &["add", "other.txt"]);
        git(&repo, &["commit", "-m", "move head"]);
        let now_head = git_head(&repo).unwrap();
        assert_ne!(submit_head, now_head);

        let out_dir = temp_dir("head-moved-out");
        fs::write(out_dir.join("reply.md"), reply_patch("one", "two")).unwrap();
        fs::write(
            out_dir.join("submitted-task.json"),
            format!(
                "{}\n",
                serde_json::to_string_pretty(&json!({
                    "task_id": "task-1",
                    "submit_head": submit_head.clone(),
                }))
                .unwrap()
            ),
        )
        .unwrap();
        let mut args = Args::new();
        args.apply_only = true;
        args.lock_timeout_seconds = 1.0;

        let code = run_lifecycle(
            args,
            None,
            "http://127.0.0.1:0".to_string(),
            out_dir.clone(),
            Some(repo.clone()),
        )
        .unwrap();
        let summary = read_json(&out_dir.join("final-summary.json")).unwrap();

        assert_eq!(code, 3);
        assert_eq!(summary.get("status"), Some(&json!("manual-apply")));
        let reason = summary
            .get("manual_apply_reason")
            .and_then(Value::as_str)
            .unwrap();
        assert!(reason.contains("worktree HEAD moved since submit"));
        assert!(reason.contains(&submit_head[..8]));
        assert!(reason.contains(&now_head[..8]));
        assert_eq!(
            git(&repo, &["status", "--porcelain", "--untracked-files=all"]),
            ""
        );
        assert_eq!(fs::read_to_string(repo.join("file.txt")).unwrap(), "one\n");
    }

    #[test]
    fn apply_result_allows_matching_submit_head() {
        let repo = init_repo("head-matching");
        let submit_head = git_head(&repo).unwrap();
        let out_dir = temp_dir("head-matching-out");
        let report = apply_result_with_submit_head(
            &reply_patch("one", "two"),
            &repo,
            &out_dir,
            None,
            Some(&submit_head),
            1.0,
        )
        .unwrap();

        assert_eq!(report.get("method"), Some(&json!("patch")));
        assert_eq!(fs::read_to_string(repo.join("file.txt")).unwrap(), "two\n");
    }

    #[test]
    fn apply_result_allows_missing_submit_head_for_backward_compatibility() {
        let repo = init_repo("head-absent");
        fs::write(repo.join("other.txt"), "other\n").unwrap();
        git(&repo, &["add", "other.txt"]);
        git(&repo, &["commit", "-m", "move head"]);
        let out_dir = temp_dir("head-absent-out");
        let report = apply_result_with_submit_head(
            &reply_patch("one", "two"),
            &repo,
            &out_dir,
            None,
            None,
            1.0,
        )
        .unwrap();

        assert_eq!(report.get("method"), Some(&json!("patch")));
        assert_eq!(fs::read_to_string(repo.join("file.txt")).unwrap(), "two\n");
    }

    #[test]
    fn apply_result_marks_inline_only_when_no_sha_table_and_no_zip() {
        // reply_patch carries no sha256 table, and daemon_out_dir is None (no run-owned zip),
        // so the apply rests on the patch alone. The cross_check field must say so rather than
        // silently passing it off as verified (zip-missing-fallback gap, Stage 5).
        let repo = init_repo("xcheck-inline-only");
        let out_dir = temp_dir("xcheck-inline-only-out");
        let report = apply_result_with_submit_head(
            &reply_patch("one", "two"),
            &repo,
            &out_dir,
            None,
            None,
            1.0,
        )
        .unwrap();

        let xcheck = report.get("cross_check").expect("cross_check present");
        assert_eq!(xcheck.get("sha_table"), Some(&json!(false)));
        assert_eq!(xcheck.get("zip"), Some(&json!("not-checked")));
        assert_eq!(xcheck.get("verified"), Some(&json!(false)));
        assert!(xcheck
            .get("note")
            .and_then(Value::as_str)
            .unwrap()
            .contains("NO independent cross-check"));
    }

    #[test]
    fn apply_result_marks_verified_when_sha_table_present() {
        // A reply with a matching sha256 table gives one independent channel -> verified, even
        // with no run-owned zip.
        let repo = init_repo("xcheck-sha");
        let out_dir = temp_dir("xcheck-sha-out");
        // The applied file ends as "two\n"; compute its sha256 for the table.
        let applied_sha = {
            use sha2::{Digest, Sha256};
            let mut h = Sha256::new();
            h.update(b"two\n");
            format!("{:x}", h.finalize())
        };
        let reply = format!(
            "ChatGPT Pro\n\ndiff --git a/file.txt b/file.txt\n--- a/file.txt\n+++ b/file.txt\n@@ -1 +1 @@\n-one\n+two\n\n| File | SHA-256 |\n| --- | --- |\n| file.txt | {applied_sha} |\n"
        );
        let report =
            apply_result_with_submit_head(&reply, &repo, &out_dir, None, None, 1.0).unwrap();

        let xcheck = report.get("cross_check").expect("cross_check present");
        assert_eq!(xcheck.get("sha_table"), Some(&json!(true)));
        assert_eq!(xcheck.get("verified"), Some(&json!(true)));
    }

    #[test]
    fn apply_result_zip_absent_is_non_fatal() {
        // The run-owned-zip cross-check is OPTIONAL: a daemon out dir with NO zip must not fail the
        // apply (the patch still applies). The cross_check posture records zip "absent" rather than
        // erroring.
        let repo = init_repo("xcheck-zip-absent");
        let out_dir = temp_dir("xcheck-zip-absent-out");
        let daemon_out = temp_dir("xcheck-zip-absent-daemon"); // exists, but has no downloads/ zip
        let report = apply_result_with_submit_head(
            &reply_patch("one", "two"),
            &repo,
            &out_dir,
            Some(&daemon_out),
            None,
            1.0,
        )
        .unwrap();

        let xcheck = report.get("cross_check").expect("cross_check present");
        assert_eq!(xcheck.get("zip"), Some(&json!("absent")));
        assert_eq!(fs::read_to_string(repo.join("file.txt")).unwrap(), "two\n");
    }

    #[test]
    fn record_build_context_captures_head_and_in_tree_preimages() {
        // The recorded context must carry the worktree HEAD and a preimage for each attached file
        // that lives INSIDE the worktree, keyed by repo-relative path; out-of-tree attachments are
        // excluded (we cannot meaningfully gate them).
        let repo = init_repo("buildctx");
        let head = git_head(&repo).unwrap();
        let in_tree = fs::canonicalize(repo.join("file.txt")).unwrap();
        let outside = temp_dir("buildctx-outside").join("ext.txt");
        fs::write(&outside, "external\n").unwrap();
        let outside = fs::canonicalize(&outside).unwrap();

        let ctx = record_build_context(Some(&repo), &[in_tree.clone(), outside]);
        assert_eq!(ctx.base_head.as_deref(), Some(head.as_str()));
        let expected = sha256_file(&in_tree).unwrap();
        assert_eq!(ctx.preimages.get("file.txt"), Some(&expected));
        assert_eq!(
            ctx.preimages.len(),
            1,
            "out-of-tree attachment must be excluded"
        );

        // No worktree -> empty context (base-drift gate becomes a no-op).
        let empty = record_build_context(None, &[in_tree]);
        assert!(empty.base_head.is_none());
        assert!(empty.preimages.is_empty());
    }

    #[test]
    fn github_handoff_success_requires_a_real_head_advance() {
        let unchanged = json!({
            "ok": true,
            "baseline_head": "aaaaaaaa",
            "head_before": "aaaaaaaa",
            "remote_head": "aaaaaaaa",
            "fetched_head": "aaaaaaaa",
            "head_after": "aaaaaaaa",
        });
        assert!(!github_pull_applied(&unchanged));

        let advanced = json!({
            "ok": true,
            "baseline_head": "aaaaaaaa",
            "head_before": "aaaaaaaa",
            "remote_head": "bbbbbbbb",
            "fetched_head": "bbbbbbbb",
            "head_after": "bbbbbbbb",
        });
        assert!(github_pull_applied(&advanced));
        assert!(!github_pull_applied(&json!({
            "ok": false,
            "baseline_head": "aaaaaaaa",
            "head_before": "aaaaaaaa",
            "remote_head": "bbbbbbbb",
            "fetched_head": "bbbbbbbb",
            "head_after": "bbbbbbbb",
        })));
        assert!(!github_pull_applied(&json!({ "ok": true })));
    }

    #[test]
    fn git_snapshot_reads_captured_blobs_instead_of_dirty_worktree_bytes() {
        use std::io::Read as _;

        let repo = init_repo("git-object-snapshot");
        let captured_head = git_head(&repo).unwrap();
        fs::write(repo.join("file.txt"), "dirty replacement\n").unwrap();
        let out = temp_dir("git-object-snapshot-out").join(GITHUB_ARCHIVE_NAME);

        build_git_archive(&repo, &out, &captured_head).unwrap();

        let file = fs::File::open(&out).unwrap();
        let mut archive = zip::ZipArchive::new(file).unwrap();
        let mut member = archive.by_name("file.txt").unwrap();
        let mut contents = String::new();
        member.read_to_string(&mut contents).unwrap();
        assert_eq!(contents, "one\n");
    }

    #[test]
    fn github_destination_parser_accepts_only_exact_github_repository_urls() {
        for remote in [
            "git@github.com:example-owner/webai-dispatch.git",
            "ssh://git@github.com/example-owner/webai-dispatch.git",
            "https://github.com/example-owner/webai-dispatch.git",
        ] {
            assert_eq!(
                github_name_with_owner(remote).as_deref(),
                Some("example-owner/webai-dispatch")
            );
        }
        for remote in [
            "git@gitlab.com:example-owner/webai-dispatch.git",
            "https://github.example/example-owner/webai-dispatch.git",
            "https://github.com/example-owner/webai-dispatch/extra",
            "/tmp/local-bare",
        ] {
            assert_eq!(github_name_with_owner(remote), None, "{remote}");
        }
    }

    #[test]
    fn github_metadata_requires_exact_private_destination() {
        let expected = "example-owner/webai-dispatch";
        let remote = "git@github.com:example-owner/webai-dispatch.git";
        let accepted = validate_github_metadata(
            expected,
            remote,
            GithubRepoMetadata {
                name_with_owner: expected.to_string(),
                visibility: "PRIVATE".to_string(),
                url: "https://github.com/example-owner/webai-dispatch".to_string(),
            },
        )
        .unwrap();
        assert_eq!(accepted.name_with_owner, expected);
        assert_eq!(accepted.remote_url, remote);

        for (metadata, kind) in [
            (
                GithubRepoMetadata {
                    name_with_owner: "someone/webai-dispatch".to_string(),
                    visibility: "PRIVATE".to_string(),
                    url: "https://github.com/someone/webai-dispatch".to_string(),
                },
                "github-repository-mismatch",
            ),
            (
                GithubRepoMetadata {
                    name_with_owner: expected.to_string(),
                    visibility: "PUBLIC".to_string(),
                    url: "https://github.com/example-owner/webai-dispatch".to_string(),
                },
                "github-visibility-invalid",
            ),
            (
                GithubRepoMetadata {
                    name_with_owner: expected.to_string(),
                    visibility: "INTERNAL".to_string(),
                    url: "https://github.com/example-owner/webai-dispatch".to_string(),
                },
                "github-visibility-invalid",
            ),
        ] {
            assert_eq!(
                validate_github_metadata(expected, remote, metadata)
                    .unwrap_err()
                    .kind,
                kind
            );
        }
    }

    #[test]
    fn github_publication_rejects_unrelated_origin_before_push() {
        let repo = init_repo("reject-unrelated-origin");
        let branch = current_branch(&repo).unwrap();
        let head = git_head(&repo).unwrap();
        let remote = init_bare_repo("reject-unrelated-origin-remote");
        git(
            &repo,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );

        let err = ensure_github_remote_and_push(&repo, &branch, &head).unwrap_err();

        assert_eq!(err.kind, "github-origin-invalid");
        assert!(
            !run_git(
                &remote,
                ["rev-parse", "--verify", &format!("refs/heads/{branch}")]
            )
            .success(),
            "destination validation must fail before git push creates the branch"
        );
    }

    #[test]
    fn github_publication_pushes_captured_sha_to_explicit_branch_ref() {
        let repo = init_repo("explicit-github-ref");
        let branch = current_branch(&repo).unwrap();
        let head = git_head(&repo).unwrap();
        let remote = init_bare_repo("explicit-github-ref-remote");
        git(
            &repo,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        let misleading_refspec = format!("refs/heads/{branch}:refs/heads/side-channel");
        git(
            &repo,
            &["config", "remote.origin.push", &misleading_refspec],
        );

        let destination = GithubDestination {
            name_with_owner: "test/local-bare".to_string(),
            remote_url: remote.to_string_lossy().to_string(),
            web_url: "https://github.com/test/local-bare".to_string(),
        };
        let publication = push_captured_sha(&repo, &branch, &head, false, &destination).unwrap();

        assert_eq!(publication.remote_head, head);
        assert_eq!(publication.remote_ref, format!("refs/heads/{branch}"));
        assert_eq!(remote_branch_sha(&repo, "origin", &branch).unwrap(), head);
        let side = run_git(
            &remote,
            ["rev-parse", "--verify", "refs/heads/side-channel"],
        );
        assert!(
            !side.success(),
            "configured default push refspec must be ignored"
        );
    }

    #[test]
    fn github_transport_rejects_pushurl_and_local_url_rewrites() {
        let repo = init_repo("reject-git-transport-overrides");
        let approved = init_bare_repo("reject-git-transport-approved");
        let alternate = init_bare_repo("reject-git-transport-alternate");
        let approved_url = approved.to_string_lossy().to_string();
        let alternate_url = alternate.to_string_lossy().to_string();
        git(&repo, &["remote", "add", "origin", &approved_url]);

        git(&repo, &["config", "remote.origin.pushurl", &alternate_url]);
        let pushurl = validated_origin_transport(&repo, None).unwrap_err();
        assert_eq!(pushurl.kind, "github-git-config-invalid");
        git(&repo, &["config", "--unset-all", "remote.origin.pushurl"]);

        git(
            &repo,
            &["config", "--add", "remote.origin.url", &alternate_url],
        );
        let multiple = validated_origin_transport(&repo, None).unwrap_err();
        assert_eq!(multiple.kind, "github-origin-invalid");
        git(&repo, &["config", "--unset-all", "remote.origin.url"]);
        git(&repo, &["config", "remote.origin.url", &approved_url]);

        let rewrite_key = format!("url.{alternate_url}.pushInsteadOf");
        git(&repo, &["config", &rewrite_key, &approved_url]);
        let rewrite = validated_origin_transport(&repo, None).unwrap_err();
        assert_eq!(rewrite.kind, "github-git-config-invalid");

        let branch = current_branch(&repo).unwrap();
        assert!(
            !run_git(
                &alternate,
                ["rev-parse", "--verify", &format!("refs/heads/{branch}")]
            )
            .success(),
            "transport validation must fail before the alternate receives objects"
        );
    }

    #[test]
    fn github_publication_ignores_post_validation_origin_and_url_rewrites() {
        let repo = init_repo("captured-publication-url");
        let branch = current_branch(&repo).unwrap();
        let head = git_head(&repo).unwrap();
        let approved = init_bare_repo("captured-publication-approved");
        let alternate = init_bare_repo("captured-publication-alternate");
        let approved_url = approved.to_string_lossy().to_string();
        let alternate_url = alternate.to_string_lossy().to_string();
        git(&repo, &["remote", "add", "origin", &approved_url]);
        assert_eq!(
            validated_origin_transport(&repo, None).unwrap(),
            approved_url
        );

        let destination = GithubDestination {
            name_with_owner: "test/approved".to_string(),
            remote_url: approved_url.clone(),
            web_url: "https://github.com/test/approved".to_string(),
        };
        git(&repo, &["remote", "set-url", "origin", &alternate_url]);
        let rewrite_key = format!("url.{alternate_url}.insteadOf");
        git(&repo, &["config", &rewrite_key, &approved_url]);

        let publication = push_captured_sha(&repo, &branch, &head, false, &destination).unwrap();
        assert_eq!(publication.remote_head, head);
        assert_eq!(
            run_git(
                &approved,
                ["rev-parse", "--verify", &format!("refs/heads/{branch}")]
            )
            .stdout
            .trim(),
            head,
            "a rewrite inserted into the source repository after validation must not redirect the isolated push"
        );
        assert!(
            !run_git(
                &alternate,
                ["rev-parse", "--verify", &format!("refs/heads/{branch}")]
            )
            .success(),
            "mutating origin must not redirect a push that uses the captured URL"
        );
    }

    #[cfg(unix)]
    #[test]
    fn github_publication_neutralizes_pre_push_hooks() {
        use std::os::unix::fs::PermissionsExt as _;

        let repo = init_repo("publication-no-hooks");
        let branch = current_branch(&repo).unwrap();
        let head = git_head(&repo).unwrap();
        let remote = init_bare_repo("publication-no-hooks-remote");
        let remote_url = remote.to_string_lossy().to_string();
        git(&repo, &["remote", "add", "origin", &remote_url]);
        let hook = repo.join(".git/hooks/pre-push");
        fs::write(&hook, "#!/bin/sh\nprintf ran > hook-ran\nexit 71\n").unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        let destination = GithubDestination {
            name_with_owner: "test/no-hooks".to_string(),
            remote_url,
            web_url: "https://github.com/test/no-hooks".to_string(),
        };

        push_captured_sha(&repo, &branch, &head, false, &destination).unwrap();

        assert!(!repo.join("hook-ran").exists());
    }

    #[test]
    fn verified_github_pull_binds_remote_branch_ancestry_and_final_sha() {
        let repo = init_repo("verified-github-pull");
        let branch = current_branch(&repo).unwrap();
        let baseline = git_head(&repo).unwrap();
        let remote = init_bare_repo("verified-github-pull-remote");
        git(
            &repo,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        let destination = GithubDestination {
            name_with_owner: "test/local-bare".to_string(),
            remote_url: remote.to_string_lossy().to_string(),
            web_url: "https://github.com/test/local-bare".to_string(),
        };
        push_captured_sha(&repo, &branch, &baseline, false, &destination).unwrap();
        let expected_remote = git_remote_url(&repo).unwrap();

        let wrong_remote = verified_git_pull(
            &repo,
            "/tmp/not-the-recorded-origin",
            &branch,
            &baseline,
            1.0,
        );
        assert!(!github_pull_applied(&wrong_remote));
        assert_eq!(
            wrong_remote.get("error_kind"),
            Some(&json!("github-origin-mismatch"))
        );
        assert_eq!(git_head(&repo).as_deref(), Some(baseline.as_str()));

        let author = clone_for_remote_change(&remote, "verified-github-pull-author", &branch);
        fs::write(author.join("file.txt"), "remote result\n").unwrap();
        git(&author, &["add", "file.txt"]);
        git(&author, &["commit", "-m", "remote result"]);
        let target = format!("HEAD:refs/heads/{branch}");
        git(&author, &["push", "origin", &target]);
        let remote_result = git_head(&author).unwrap();

        let pull = verified_git_pull(&repo, &expected_remote, &branch, &baseline, 1.0);

        assert!(github_pull_applied(&pull), "{pull:#}");
        assert_eq!(pull.get("remote_head"), Some(&json!(remote_result)));
        assert_eq!(git_head(&repo), Some(remote_result.clone()));
        assert_eq!(
            fs::read_to_string(repo.join("file.txt")).unwrap(),
            "remote result\n"
        );

        let unchanged = verified_git_pull(&repo, &expected_remote, &branch, &remote_result, 1.0);
        assert!(!github_pull_applied(&unchanged));
        assert_eq!(
            unchanged.get("error_kind"),
            Some(&json!("github-no-commit"))
        );
    }

    #[test]
    fn verified_github_pull_rejects_non_descendant_remote_result() {
        let repo = init_repo("non-descendant-github-pull");
        let branch = current_branch(&repo).unwrap();
        let baseline = git_head(&repo).unwrap();
        let remote = init_bare_repo("non-descendant-github-pull-remote");
        git(
            &repo,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        let destination = GithubDestination {
            name_with_owner: "test/local-bare".to_string(),
            remote_url: remote.to_string_lossy().to_string(),
            web_url: "https://github.com/test/local-bare".to_string(),
        };
        push_captured_sha(&repo, &branch, &baseline, false, &destination).unwrap();
        let expected_remote = git_remote_url(&repo).unwrap();

        let author = clone_for_remote_change(&remote, "non-descendant-author", &branch);
        git(&author, &["checkout", "--orphan", "replacement"]);
        fs::write(author.join("file.txt"), "unrelated result\n").unwrap();
        git(&author, &["add", "--all"]);
        git(&author, &["commit", "-m", "unrelated result"]);
        let target = format!("HEAD:refs/heads/{branch}");
        git(&author, &["push", "--force", "origin", &target]);

        let pull = verified_git_pull(&repo, &expected_remote, &branch, &baseline, 1.0);

        assert!(!github_pull_applied(&pull));
        assert_eq!(
            pull.get("error_kind"),
            Some(&json!("github-non-descendant"))
        );
        assert_eq!(git_head(&repo).as_deref(), Some(baseline.as_str()));
        assert_eq!(fs::read_to_string(repo.join("file.txt")).unwrap(), "one\n");
    }

    #[test]
    fn verified_github_pull_rejects_url_rewrite_inserted_after_validation() {
        let repo = init_repo("post-validation-rewrite-pull");
        let branch = current_branch(&repo).unwrap();
        let baseline = git_head(&repo).unwrap();
        let approved = init_bare_repo("post-validation-rewrite-approved");
        let alternate = init_bare_repo("post-validation-rewrite-alternate");
        let approved_url = approved.to_string_lossy().to_string();
        let alternate_url = alternate.to_string_lossy().to_string();
        git(&repo, &["remote", "add", "origin", &approved_url]);
        let destination = GithubDestination {
            name_with_owner: "test/approved".to_string(),
            remote_url: approved_url.clone(),
            web_url: "https://github.com/test/approved".to_string(),
        };
        push_captured_sha(&repo, &branch, &baseline, false, &destination).unwrap();

        let author = clone_for_remote_change(&approved, "post-validation-rewrite-author", &branch);
        fs::write(author.join("file.txt"), "approved result\n").unwrap();
        git(&author, &["add", "file.txt"]);
        git(&author, &["commit", "-m", "approved result"]);
        git(
            &author,
            &["push", "origin", &format!("HEAD:refs/heads/{branch}")],
        );
        let rewrite_key = format!("url.{alternate_url}.insteadOf");

        let pull = verified_git_pull_with_post_validation(
            &repo,
            &approved_url,
            &branch,
            &baseline,
            1.0,
            || {
                git(&repo, &["config", &rewrite_key, &approved_url]);
            },
        );

        assert!(!github_pull_applied(&pull), "{pull:#}");
        assert_eq!(
            pull.get("error_kind"),
            Some(&json!("github-origin-mismatch"))
        );
        assert_eq!(git_head(&repo).as_deref(), Some(baseline.as_str()));
        assert_eq!(fs::read_to_string(repo.join("file.txt")).unwrap(), "one\n");
        assert!(
            !run_git(
                &alternate,
                ["rev-parse", "--verify", &format!("refs/heads/{branch}")]
            )
            .success(),
            "the post-validation rewrite destination must remain untouched"
        );
    }

    #[test]
    fn verified_github_pull_fails_before_fetch_when_worktree_is_locked() {
        let repo = init_repo("locked-github-pull");
        let branch = current_branch(&repo).unwrap();
        let baseline = git_head(&repo).unwrap();
        let remote = init_bare_repo("locked-github-pull-remote");
        let remote_url = remote.to_string_lossy().to_string();
        git(&repo, &["remote", "add", "origin", &remote_url]);
        let _lock = WorktreeLock::new(&repo, 0.0, 0.5).unwrap();

        let pull = verified_git_pull(&repo, &remote_url, &branch, &baseline, 0.0);

        assert_eq!(
            pull.get("error_kind"),
            Some(&json!("github-worktree-locked"))
        );
        assert_eq!(git_head(&repo).as_deref(), Some(baseline.as_str()));
    }

    #[test]
    fn failed_post_merge_verification_restores_exact_baseline() {
        let repo = init_repo("github-pull-rollback");
        let branch = current_branch(&repo).unwrap();
        let baseline = git_head(&repo).unwrap();
        fs::write(repo.join("file.txt"), "advanced\n").unwrap();
        git(&repo, &["add", "file.txt"]);
        git(&repo, &["commit", "-m", "advanced"]);
        assert_ne!(git_head(&repo).as_deref(), Some(baseline.as_str()));
        fs::write(repo.join("created-during-apply.tmp"), "transient\n").unwrap();

        let report = github_pull_failure_with_rollback(
            json!({"ok": false}),
            &repo,
            &branch,
            &baseline,
            "github-post-merge-mismatch",
            "injected post-merge mismatch",
        );

        assert_eq!(report.get("rollback_ok"), Some(&json!(true)));
        assert_eq!(git_head(&repo).as_deref(), Some(baseline.as_str()));
        assert_eq!(fs::read_to_string(repo.join("file.txt")).unwrap(), "one\n");
        assert!(!repo.join("created-during-apply.tmp").exists());
        assert!(run_git(&repo, ["status", "--porcelain"]).stdout.is_empty());
    }

    #[test]
    fn git_snapshot_is_gate_canonical_even_when_tracked_content_needs_owner_policy() {
        let repo = init_repo("canonical-git-snapshot");
        let token = format!("{}{}", ["sk", "-"].concat(), "A".repeat(24));
        fs::write(
            repo.join("asset.bin"),
            [token.as_bytes(), &[0, 1, 2]].concat(),
        )
        .unwrap();
        git(&repo, &["add", "asset.bin"]);
        git(&repo, &["commit", "-m", "add binary asset"]);

        let out = temp_dir("canonical-git-snapshot-out").join(GITHUB_ARCHIVE_NAME);
        build_git_archive(&repo, &out, &git_head(&repo).unwrap()).unwrap();
        let verified = gate::verify_archive_upload_with_content_policy(&out, false).unwrap();
        assert_eq!(verified.member_count, 2);
        assert!(gate::verify_archive_upload(&out).is_err());
    }

    fn fake_secret_value() -> String {
        ["al", "pha", "123", "beta", "456"].concat()
    }

    fn temp_dir(label: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "webai-implement-test-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_else(|_| Duration::from_secs(0))
                .as_nanos()
        ));
        if dir.exists() {
            fs::remove_dir_all(&dir).unwrap();
        }
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn init_repo(label: &str) -> PathBuf {
        let repo = temp_dir(label);
        git(&repo, &["init"]);
        git(
            &repo,
            &["config", "user.email", "executor-test@example.invalid"],
        );
        git(&repo, &["config", "user.name", "Executor Test"]);
        fs::write(repo.join("file.txt"), "one\n").unwrap();
        git(&repo, &["add", "file.txt"]);
        git(&repo, &["commit", "-m", "initial"]);
        repo
    }

    fn init_bare_repo(label: &str) -> PathBuf {
        let repo = temp_dir(label);
        git(&repo, &["init", "--bare"]);
        repo
    }

    fn clone_for_remote_change(remote: &Path, label: &str, branch: &str) -> PathBuf {
        let parent = temp_dir(label);
        let clone = parent.join("clone");
        let output = Command::new("git")
            .args(["clone", "--branch", branch])
            .arg(remote)
            .arg(&clone)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git clone failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        git(
            &clone,
            &["config", "user.email", "executor-test@example.invalid"],
        );
        git(&clone, &["config", "user.name", "Executor Test"]);
        clone
    }

    fn git(root: &Path, args: &[&str]) -> String {
        let proc = crate::apply::run_git(root, args.iter().copied());
        assert_eq!(
            proc.status, 0,
            "git {:?} failed\nstdout:\n{}\nstderr:\n{}",
            args, proc.stdout, proc.stderr
        );
        proc.stdout
    }

    fn reply_patch(old: &str, new: &str) -> String {
        format!(
            "ChatGPT Pro\n\ndiff --git a/file.txt b/file.txt\n--- a/file.txt\n+++ b/file.txt\n@@ -1 +1 @@\n-{old}\n+{new}\n"
        )
    }
}
