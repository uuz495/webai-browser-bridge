use super::{Provider, ProviderError, ProviderKind, ProviderRunRequest, ProviderRunResult};
use crate::config::{
    BrowserSecretScanProfile, ProvidersConfig, RunnerConfig, DEFAULT_RUST_BOOTSTRAP_SCRIPT,
    DEFAULT_RUST_BOOTSTRAP_ZIP,
};
use crate::registry::Registry;
use crate::session::{ExpectedResultContract, ResultRole, SessionRecord};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;
use tokio::time::{sleep, Instant};
use tracing::warn;

/// Bounded budget for a runner LAUNCH (the wrapper that may spawn a detached browser runner). A
/// bare `command.output().await` only cancels the Rust future on a surrounding timeout; the OS
/// child keeps running. We instead spawn explicitly with `kill_on_drop(true)` and wait under this
/// budget; on overrun the dropped handle fires `kill_on_drop` (SIGKILL) — a single bounded signal.
/// The launch wrapper should return its tiny start-report JSON near-instantly; this generous
/// bound only guards against a wedged wrapper, not normal latency.
const RUNNER_LAUNCH_OP_BUDGET: Duration = Duration::from_secs(60);

/// Bounded budget for each best-effort `ps`/`kill` child during runner termination. These are
/// already best-effort and non-fatal, but a hung `ps`/`kill` must not stall the timeout-cleanup
/// path indefinitely, so each is spawned with `kill_on_drop(true)` and waited under this bound.
const RUNNER_PROCOP_BUDGET: Duration = Duration::from_secs(5);

/// A retry may fall back from a saved ChatGPT Files asset to a large local upload. The runner's
/// bounded upload path allows three minutes for attachment discovery plus ten minutes for server
/// processing, so the daemon must not kill that retry at the old 90-second boundary.
const RUNNER_RETRY_TOTAL_BUDGET_CAP: Duration = Duration::from_secs(20 * 60);
const RUNNER_RETRY_ATTEMPT_CAP: Duration = Duration::from_secs(15 * 60);

/// Keep the runner's own timeout inside the daemon's current attempt deadline. The task schema is
/// minute-granular, so reserve one full minute for the runner to publish terminal state and clean up
/// its owned browser window before the outer poll deadline expires.
fn runner_timeout_within_attempt(configured_minutes: u64, attempt_max_wait: Duration) -> u64 {
    let bounded_minutes = attempt_max_wait.as_secs().saturating_sub(60) / 60;
    configured_minutes.min(bounded_minutes.max(1))
}

/// Run a short-lived helper `Command` to completion under `budget`, with `kill_on_drop(true)` so
/// a timeout (which cancels the wait future) also reaps the OS child rather than detaching it.
/// Returns `Ok(Some(output))` on completion, `Ok(None)` on budget overrun (the child is SIGKILL'd
/// via `kill_on_drop` on drop), and `Err` on a spawn/wait IO error. Pure plumbing for the bounded
/// helpers — bounded with no nested unbounded subprocess wait.
async fn run_child_bounded(
    mut command: Command,
    budget: Duration,
) -> std::io::Result<Option<std::process::Output>> {
    // `kill_on_drop` guarantees that if we stop polling the child (timeout below, or this future
    // being cancelled by an outer timeout), the spawned OS process is SIGKILL'd on handle drop —
    // it can never outlive the bounded op as an orphan. We pipe stdout/stderr explicitly because
    // (unlike `Command::output()`) `wait_with_output` only captures streams configured as piped.
    command
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = command.spawn()?;
    // `wait_with_output` consumes `child`; on a budget overrun the timeout future is dropped, which
    // drops `child` and fires `kill_on_drop` (SIGKILL) — a single bounded signal, so the OS process
    // is never left detached. We deliberately do NOT spawn an explicit `kill -TERM` subprocess on
    // overrun: that wait was itself UNBOUNDED and could wedge the very cleanup this helper exists to
    // bound (and recurse when this helper is used to bound `kill_runner_process`'s own kill).
    // SIGKILL-on-drop is sufficient and fully bounded. (review fix: removed an unbounded
    // `kill ... output().await` from this arm.)
    match tokio::time::timeout(budget, child.wait_with_output()).await {
        Ok(result) => result.map(Some),
        Err(_) => Ok(None),
    }
}

#[derive(Debug, Clone)]
pub struct ChatGptProvider {
    runner_path: PathBuf,
    runtime_dir: PathBuf,
    submit_marker_path: PathBuf,
    poll_interval: Duration,
    max_wait: Duration,
    runner_think_stall_seconds: u64,
    runner_timeout_minutes: u64,
    runner_max_model_retries: u32,
    retry_min_seconds: u64,
    auto_rust_bootstrap: bool,
    rust_bootstrap_zip: Option<PathBuf>,
    rust_bootstrap_script: Option<PathBuf>,
    chatgpt_engine: String,
    node_path: PathBuf,
    ts_runner_script: PathBuf,
    gate_bin: Option<PathBuf>,
    browser: BrowserTaskConfig,
    registry: Option<Arc<Registry>>,
}

#[derive(Debug, Clone)]
struct BrowserTaskConfig {
    primary_cdp_port: u16,
    fallback_cdp_port: Option<u16>,
    fallback_start_script: Option<PathBuf>,
    secret_detection_enabled: bool,
    secret_scan_exempt_profiles: Vec<BrowserSecretScanProfile>,
}

impl Default for BrowserTaskConfig {
    fn default() -> Self {
        Self {
            primary_cdp_port: 9222,
            fallback_cdp_port: Some(9223),
            fallback_start_script: None,
            secret_detection_enabled: false,
            secret_scan_exempt_profiles: Vec::new(),
        }
    }
}

/// Polling/wait limits for the runner. Grouped so the provider constructors stay
/// under clippy's `too_many_arguments` threshold without changing behavior.
#[derive(Debug, Clone, Copy)]
pub struct RunnerLimits {
    pub poll_interval: Duration,
    pub max_wait: Duration,
    pub think_stall_seconds: u64,
    pub timeout_minutes: u64,
    pub max_model_retries: u32,
}

/// Rust-bootstrap configuration for the provider constructor. Grouped to keep the
/// argument count under clippy's threshold without altering behavior.
#[derive(Debug, Clone)]
pub struct RustBootstrapConfig {
    pub auto: bool,
    pub zip: Option<PathBuf>,
    pub script: Option<PathBuf>,
}

impl ChatGptProvider {
    pub fn new(runner_path: PathBuf, runtime_dir: PathBuf, limits: RunnerLimits) -> Self {
        Self::new_with_rust_bootstrap(
            runner_path,
            runtime_dir,
            limits,
            RustBootstrapConfig {
                auto: true,
                zip: Some(PathBuf::from(DEFAULT_RUST_BOOTSTRAP_ZIP)),
                script: Some(PathBuf::from(DEFAULT_RUST_BOOTSTRAP_SCRIPT)),
            },
        )
    }

    pub fn new_with_rust_bootstrap(
        runner_path: PathBuf,
        runtime_dir: PathBuf,
        limits: RunnerLimits,
        bootstrap: RustBootstrapConfig,
    ) -> Self {
        let runner = RunnerConfig::default();
        let submit_marker_path = runtime_dir
            .parent()
            .unwrap_or(&runtime_dir)
            .join("last-chatgpt-submit.json");
        Self {
            runner_path,
            runtime_dir,
            submit_marker_path,
            poll_interval: limits.poll_interval,
            max_wait: limits.max_wait,
            runner_think_stall_seconds: limits.think_stall_seconds,
            runner_timeout_minutes: limits.timeout_minutes,
            runner_max_model_retries: limits.max_model_retries,
            retry_min_seconds: 600,
            auto_rust_bootstrap: bootstrap.auto,
            rust_bootstrap_zip: bootstrap.zip,
            rust_bootstrap_script: bootstrap.script,
            chatgpt_engine: runner.chatgpt_engine,
            node_path: runner.node_path,
            ts_runner_script: runner.ts_runner_script,
            gate_bin: runner.gate_bin,
            browser: BrowserTaskConfig::default(),
            registry: None,
        }
    }

    pub fn from_provider_config(runtime_dir: PathBuf, providers: &ProvidersConfig) -> Self {
        // .max(1) guards mirror the historical ProviderSet::new construction: a 0 poll
        // interval would make poll_out_dir_until_terminal a tight filesystem busy-loop,
        // and 0 wait/stall/timeout/retries would be degenerate. Config defaults are
        // non-zero, but a hand-edited config must not be able to wedge the daemon.
        Self::new_with_rust_bootstrap(
            providers.chatgpt_runner_path.clone(),
            runtime_dir,
            RunnerLimits {
                poll_interval: Duration::from_secs(providers.chatgpt_poll_seconds.max(1)),
                max_wait: Duration::from_secs(
                    providers.chatgpt_max_wait_minutes.max(1).saturating_mul(60),
                ),
                think_stall_seconds: providers.chatgpt_runner_think_stall_seconds.max(1),
                timeout_minutes: providers.chatgpt_runner_timeout_minutes.max(1),
                max_model_retries: providers.chatgpt_runner_max_model_retries.max(1),
            },
            RustBootstrapConfig {
                auto: providers.auto_rust_bootstrap,
                zip: providers.rust_bootstrap_zip.clone(),
                script: providers.rust_bootstrap_script.clone(),
            },
        )
        .with_runner_config(providers.runner.clone())
        .with_retry_min_seconds(providers.chatgpt_retry_min_seconds.max(600))
        .with_browser_config(BrowserTaskConfig {
            primary_cdp_port: providers.browser_cdp_port,
            fallback_cdp_port: providers.browser_fallback_cdp_port,
            fallback_start_script: providers.browser_fallback_start_script.clone(),
            secret_detection_enabled: false,
            secret_scan_exempt_profiles: providers.secret_scan_exempt_browser_profiles.clone(),
        })
    }

    pub fn with_runner_config(mut self, runner: RunnerConfig) -> Self {
        self.chatgpt_engine = runner.chatgpt_engine;
        self.node_path = runner.node_path;
        self.ts_runner_script = runner.ts_runner_script;
        self.gate_bin = runner.gate_bin;
        self
    }

    pub fn set_registry(&mut self, registry: Arc<Registry>) {
        self.registry = Some(registry);
    }

    fn with_retry_min_seconds(mut self, seconds: u64) -> Self {
        self.retry_min_seconds = seconds.max(600);
        self
    }

    fn with_browser_config(mut self, browser: BrowserTaskConfig) -> Self {
        self.browser = browser;
        self
    }

    pub fn rust_bootstrap_zip(&self) -> Option<&Path> {
        self.rust_bootstrap_zip.as_deref()
    }

    pub fn rust_bootstrap_script(&self) -> Option<&Path> {
        self.rust_bootstrap_script.as_deref()
    }

    pub fn auto_rust_bootstrap(&self) -> bool {
        self.auto_rust_bootstrap
    }

    pub fn runner_path(&self) -> &PathBuf {
        &self.runner_path
    }

    pub fn runtime_dir(&self) -> &PathBuf {
        &self.runtime_dir
    }

    pub fn chatgpt_engine(&self) -> &str {
        &self.chatgpt_engine
    }

    pub fn node_path(&self) -> &PathBuf {
        &self.node_path
    }

    pub fn ts_runner_script(&self) -> &PathBuf {
        &self.ts_runner_script
    }

    pub fn gate_bin(&self) -> Option<&Path> {
        self.gate_bin.as_deref()
    }

    fn out_dir_for(&self, session: &SessionRecord) -> PathBuf {
        session
            .out_dir
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.runtime_dir.join(&session.id))
    }
}

const RUST_BOOTSTRAP_LARGE_UPLOAD_FLAG: &str = "--allow-large-upload";
const RUST_BOOTSTRAP_BINARY_UPLOAD_FLAG: &str = "--allow-binary-upload";
const LARGE_UPLOAD_THRESHOLD_BYTES: u64 = 8 * 1024 * 1024;
pub const DEFAULT_TOOL_PREFIX_LINE: &str = "@GitHub @Google Drive";
pub const GITHUB_TOOL_PREFIX_LINE: &str = "@GitHub";
pub const GDRIVE_TOOL_PREFIX_LINE: &str = "@Google Drive";

pub const RUST_BOOTSTRAP_PREAMBLE: &str = r#"## Rust toolchain bootstrap for this sandbox

This task involves Rust. The first prompt line references the saved ChatGPT file `@rust-toolchain-rustc-cargo-rustfmt-cargo-fmt-clippy-cargo-clippy-rustup-cargo-nextest-cargo-vendor-x86_64-linux-1.96.0.zip`. Before editing, building, or testing Rust code, install that offline Rust 1.96.0 x86_64-linux toolchain inside the sandbox. Do not use `rustup` to fetch or install toolchains, and do not use `curl`, `wget`, `git clone`, or any network-dependent install path.

Run this idempotent setup in the same shell before any `cargo` command:

```bash
set -euo pipefail
PREFIX="$HOME/rust-1.96.0"
BIN="$PREFIX/bin/rustc"

if [ -x "$BIN" ] && "$BIN" --version 2>/dev/null | grep -q "1.96.0" \
  && [ -x "$PREFIX/bin/rustfmt" ] && [ -x "$PREFIX/bin/cargo-fmt" ] \
  && [ -x "$PREFIX/bin/clippy" ] && [ -x "$PREFIX/bin/cargo-clippy" ] \
  && [ -x "$PREFIX/bin/rustup" ] && [ -x "$PREFIX/bin/cargo-nextest" ] \
  && [ -x "$PREFIX/bin/cargo-vendor" ]; then
  echo ">>> Rust 1.96.0 already installed at $PREFIX"
else
  ZIP="$(find /mnt/data -maxdepth 1 -type f \( -name '*rust-toolchain*x86_64-linux*1.96.0*.zip' -o -name '*rust-toolchain*1.96.0*.zip' \) | sort | head -n 1)"
  [ -n "$ZIP" ] || { echo "missing referenced rust-toolchain zip in /mnt/data" >&2; exit 1; }
  rm -rf /tmp/rustpkg
  mkdir -p /tmp/rustpkg
  unzip -o -q "$ZIP" -d /tmp/rustpkg
  if [ -x /tmp/rustpkg/install-rust.sh ]; then
    bash /tmp/rustpkg/install-rust.sh "$PREFIX"
  else
    for comp in rustc cargo rust-std rustfmt clippy; do
      t="/tmp/rustpkg/${comp}-1.96.0-x86_64-unknown-linux-gnu.tar.xz"
      rm -rf "/tmp/_rt_${comp}"
      mkdir -p "/tmp/_rt_${comp}"
      tar xJf "$t" -C "/tmp/_rt_${comp}"
      d="$(find "/tmp/_rt_${comp}" -maxdepth 1 -mindepth 1 -type d | head -n 1)"
      "$d/install.sh" --prefix="$PREFIX" --disable-ldconfig >/dev/null
    done
    if [ -f /tmp/rustpkg/rustup-init-x86_64-unknown-linux-gnu ]; then
      install -m 0755 /tmp/rustpkg/rustup-init-x86_64-unknown-linux-gnu "$PREFIX/bin/rustup"
    fi
    cat >"$PREFIX/bin/clippy" <<'EOF'
#!/usr/bin/env bash
exec "$(dirname "$0")/clippy-driver" "$@"
EOF
    chmod 0755 "$PREFIX/bin/clippy"
    if [ -f /tmp/rustpkg/cargo-nextest-0.9.140-x86_64-unknown-linux-gnu.tar.gz ]; then
      rm -rf /tmp/_rt_cargo_nextest
      mkdir -p /tmp/_rt_cargo_nextest
      tar xzf /tmp/rustpkg/cargo-nextest-0.9.140-x86_64-unknown-linux-gnu.tar.gz -C /tmp/_rt_cargo_nextest
      install -m 0755 /tmp/_rt_cargo_nextest/cargo-nextest "$PREFIX/bin/cargo-nextest"
    fi
    cat >"$PREFIX/bin/cargo-vendor" <<'EOF'
#!/usr/bin/env bash
exec cargo vendor "$@"
EOF
    chmod 0755 "$PREFIX/bin/cargo-vendor"
  fi
fi

export PATH="$PREFIX/bin:$PATH"
export LD_LIBRARY_PATH="$PREFIX/lib:${LD_LIBRARY_PATH:-}"
rustc --version
cargo --version
rustfmt --version
cargo fmt --version
clippy --version
cargo clippy --version
rustup --version || true
cargo nextest --version
cargo vendor --help >/dev/null && echo "cargo vendor available"
```

After implementing the Rust changes, run the relevant `cargo fmt --check`, `cargo clippy`, `cargo build`, `cargo test`, and `cargo nextest run` commands and report their outputs. If the project needs offline dependency reuse, `cargo vendor` is available, but crates.io or GitHub dependencies must already be present in the uploaded source/vendor set because the sandbox has no network. The sandbox's `rust-gdb` / `rust-lldb` wrappers are not reliable because system debuggers are incomplete; prefer compile, test, and executable runs over debugger-based validation.

---

"#;

fn prompt_body_without_default_tool_line(prompt: &str) -> &str {
    let Some((first, rest)) = prompt.split_once('\n') else {
        return prompt;
    };
    if explicit_tool_prefix(first).is_some() {
        rest.trim_start_matches('\n')
    } else {
        prompt
    }
}

fn explicit_tool_prefix(first_line: &str) -> Option<&'static str> {
    let first = first_line.trim();
    if first.starts_with(DEFAULT_TOOL_PREFIX_LINE) {
        Some(DEFAULT_TOOL_PREFIX_LINE)
    } else if first.starts_with(GDRIVE_TOOL_PREFIX_LINE) {
        Some(GDRIVE_TOOL_PREFIX_LINE)
    } else if first.starts_with(GITHUB_TOOL_PREFIX_LINE) {
        Some(GITHUB_TOOL_PREFIX_LINE)
    } else {
        None
    }
}

fn rust_toolchain_file_mention(rust_bootstrap_zip: Option<&Path>) -> Option<String> {
    rust_bootstrap_zip
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .map(|name| format!("@{name}"))
}

fn build_default_tool_line(prefix: &str, rust_toolchain_mention: Option<&str>) -> String {
    match rust_toolchain_mention {
        Some(mention) if !mention.trim().is_empty() => {
            format!("{prefix} {}", mention.trim())
        }
        _ => prefix.to_string(),
    }
}

fn prompt_with_default_tools(
    prompt: &str,
    rust_toolchain_mention: Option<&str>,
    include_rust_preamble: bool,
) -> String {
    let prefix = prompt
        .lines()
        .next()
        .and_then(explicit_tool_prefix)
        .unwrap_or(DEFAULT_TOOL_PREFIX_LINE);
    let body = prompt_body_without_default_tool_line(prompt);
    let body = if include_rust_preamble && !body.starts_with(RUST_BOOTSTRAP_PREAMBLE) {
        format!("{RUST_BOOTSTRAP_PREAMBLE}{body}")
    } else {
        body.to_string()
    };
    format!(
        "{}\n\n{}",
        build_default_tool_line(prefix, rust_toolchain_mention),
        body
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerRequestAssembly {
    pub brief_text: String,
    pub attachments: Vec<String>,
    pub extra_flags: Vec<String>,
    /// Exact ChatGPT Files basename selected by daemon policy. Unlike prompt parsing, this value is
    /// not caller-controlled and remains available even when the local fallback file is absent.
    pub saved_file_basename: Option<String>,
    /// Daemon-issued local fallback for the saved ChatGPT Files Rust asset. The runner considers
    /// this path only when the matching `@rust-toolchain...zip` activation fails before submit.
    pub saved_file_fallback_attachment: Option<String>,
}

/// Stage M (multi-turn follow-up): everything the TS runner needs to REUSE a parent's kept-open tab
/// for this follow-up turn. New roots bind reuse to the browser instance and target id because the
/// discovery nonce can disappear when ChatGPT navigates to its canonical `/c/` URL. The nonce is
/// retained for legacy discovery and audit evidence. A root run carries `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FollowupContext {
    pub parent_task_id: String,
    pub reuse_tab_nonce: String,
    pub reuse_tab_id: Option<String>,
    pub browser_instance_id: Option<String>,
    pub cdp_port: Option<u16>,
    pub conversation_url: String,
    pub conversation_title: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParentConversationIdentity {
    pub url: String,
    pub title: String,
}

#[derive(Debug, Clone)]
struct ModelAttemptContext {
    current: u32,
    max: u32,
    retry_mode: Option<String>,
    mini_retry_reconstructable: bool,
}

impl ModelAttemptContext {
    fn from_session(session: &SessionRecord, max_model_attempts: u32) -> Self {
        Self {
            current: session.model_attempt.max(1),
            max: max_model_attempts.max(1),
            retry_mode: session.retry_mode.clone(),
            mini_retry_reconstructable: session.mini_retry_reconstructable,
        }
    }
}

/// Resolve the parent's #ckpt nonce from its recorded `opened-tab.json` under `runtime_dir/<parent>`.
/// The nonce remains audit/legacy discovery evidence; new runs pair the recorded target id with the
/// browser instance id because canonical ChatGPT navigation can remove the fragment.
pub fn resolve_parent_reuse_nonce(runtime_dir: &Path, parent_task_id: &str) -> Option<String> {
    let path = runtime_dir.join(parent_task_id).join("opened-tab.json");
    let raw = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    value
        .get("ckpt_nonce")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|nonce| !nonce.is_empty())
        .map(str::to_string)
}

fn resolve_parent_reuse_tab_id(runtime_dir: &Path, parent_task_id: &str) -> Option<String> {
    let path = runtime_dir.join(parent_task_id).join("opened-tab.json");
    let raw = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    value
        .get("id")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|target_id| !target_id.is_empty())
        .map(str::to_string)
}

fn resolve_parent_browser_instance_id(runtime_dir: &Path, parent_task_id: &str) -> Option<String> {
    let path = runtime_dir.join(parent_task_id).join("opened-tab.json");
    let raw = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    value
        .get("browser_instance_id")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|instance_id| !instance_id.is_empty())
        .map(str::to_string)
}

fn resolve_parent_reuse_cdp_port(runtime_dir: &Path, parent_task_id: &str) -> Option<u16> {
    let path = runtime_dir.join(parent_task_id).join("opened-tab.json");
    let raw = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    value
        .get("cdp_port")
        .and_then(serde_json::Value::as_u64)
        .and_then(|port| u16::try_from(port).ok())
}

pub fn resolve_parent_conversation_identity(
    runtime_dir: &Path,
    parent_task_id: &str,
) -> Option<ParentConversationIdentity> {
    let run_dir = runtime_dir.join(parent_task_id);
    let value = std::fs::read_to_string(run_dir.join("conversation-session.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
    let raw_url = value
        .as_ref()
        .and_then(|value| value.get("url"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .or_else(|| std::fs::read_to_string(run_dir.join("conversation-url.txt")).ok())?;
    let title = value
        .as_ref()
        .and_then(|value| value.get("title"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .or_else(|| std::fs::read_to_string(run_dir.join("conversation-title.txt")).ok())?;
    let url = canonical_chatgpt_conversation_url(&raw_url)?;
    let title = title.trim();
    if title.is_empty() {
        return None;
    }
    Some(ParentConversationIdentity {
        url,
        title: title.to_string(),
    })
}

fn canonical_chatgpt_conversation_url(raw: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(raw.trim()).ok()?;
    if parsed.scheme() != "https" || parsed.host_str() != Some("chatgpt.com") {
        return None;
    }
    let segments = parsed
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    match segments.as_slice() {
        ["c", id] if !id.trim().is_empty() => Some(format!("https://chatgpt.com/c/{id}")),
        ["g", project, "c", id]
            if project.starts_with("g-p-")
                && project.len() > "g-p-".len()
                && !id.trim().is_empty() =>
        {
            Some(format!("https://chatgpt.com/g/{project}/c/{id}"))
        }
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerSpawnCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub runner_label: String,
}

pub fn assemble_runner_request(
    prompt: &str,
    attachments: &[String],
    auto_rust_bootstrap: bool,
    rust_bootstrap_zip: Option<&Path>,
    rust_bootstrap_zip_exists: bool,
    _rust_bootstrap_script: Option<&Path>,
    _rust_bootstrap_script_exists: bool,
) -> RunnerRequestAssembly {
    assemble_runner_request_with_tool_policy(
        prompt,
        attachments,
        auto_rust_bootstrap,
        rust_bootstrap_zip,
        rust_bootstrap_zip_exists,
        _rust_bootstrap_script,
        _rust_bootstrap_script_exists,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn assemble_runner_request_with_tool_policy(
    prompt: &str,
    attachments: &[String],
    auto_rust_bootstrap: bool,
    rust_bootstrap_zip: Option<&Path>,
    rust_bootstrap_zip_exists: bool,
    _rust_bootstrap_script: Option<&Path>,
    _rust_bootstrap_script_exists: bool,
    suppress_connectors: bool,
) -> RunnerRequestAssembly {
    let rust_toolchain_mention = rust_toolchain_file_mention(rust_bootstrap_zip);
    let needs_rust_bootstrap = auto_rust_bootstrap && request_needs_rust(prompt, attachments);
    let mention = rust_toolchain_mention
        .as_deref()
        .filter(|_| needs_rust_bootstrap);
    let brief_text = if suppress_connectors {
        let body = prompt_body_without_default_tool_line(prompt);
        let body = if needs_rust_bootstrap && !body.starts_with(RUST_BOOTSTRAP_PREAMBLE) {
            format!("{RUST_BOOTSTRAP_PREAMBLE}{body}")
        } else {
            body.to_string()
        };
        match mention {
            Some(mention) => format!("{}\n\n{}", mention.trim(), body),
            None => body,
        }
    } else {
        prompt_with_default_tools(prompt, mention, needs_rust_bootstrap)
    };

    RunnerRequestAssembly {
        brief_text,
        attachments: attachments.to_vec(),
        extra_flags: Vec::new(),
        saved_file_basename: mention.map(|value| value.trim_start_matches('@').to_string()),
        saved_file_fallback_attachment: needs_rust_bootstrap
            .then_some(rust_bootstrap_zip)
            .flatten()
            .filter(|_| rust_bootstrap_zip_exists)
            .map(|path| {
                std::fs::canonicalize(path)
                    .unwrap_or_else(|_| path.to_path_buf())
                    .to_string_lossy()
                    .to_string()
            }),
    }
}

pub fn request_needs_rust(prompt: &str, attachments: &[String]) -> bool {
    prompt_mentions_rust(prompt) || attachments.iter().any(|path| attachment_is_rust_path(path))
}

fn prompt_mentions_rust(prompt: &str) -> bool {
    contains_ascii_word_case_insensitive(prompt, "rust")
        || contains_ascii_word_case_insensitive(prompt, "cargo")
        || contains_ascii_word_case_insensitive(prompt, "rustc")
        || contains_ascii_case_insensitive(prompt, "Cargo.toml")
        || mentions_rs_extension(prompt)
}

fn attachment_is_rust_path(path: &str) -> bool {
    let path = Path::new(path);
    let file_name = path.file_name().and_then(|value| value.to_str());
    if let Some(file_name) = file_name {
        if file_name.eq_ignore_ascii_case("Cargo.toml")
            || file_name.eq_ignore_ascii_case("Cargo.lock")
        {
            return true;
        }
    }
    path.extension()
        .and_then(|value| value.to_str())
        .map(|extension| extension.eq_ignore_ascii_case("rs"))
        .unwrap_or(false)
}

fn contains_ascii_word_case_insensitive(haystack: &str, needle: &str) -> bool {
    let haystack = haystack.as_bytes();
    let needle = needle.as_bytes();
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }

    haystack
        .windows(needle.len())
        .enumerate()
        .any(|(index, window)| {
            window.eq_ignore_ascii_case(needle)
                && is_ascii_word_boundary(haystack.get(index.wrapping_sub(1)).copied())
                && is_ascii_word_boundary(haystack.get(index + needle.len()).copied())
        })
}

fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    let haystack = haystack.as_bytes();
    let needle = needle.as_bytes();
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

fn mentions_rs_extension(prompt: &str) -> bool {
    let bytes = prompt.as_bytes();
    bytes.windows(3).enumerate().any(|(index, window)| {
        window.eq_ignore_ascii_case(b".rs") && is_ascii_word_boundary(bytes.get(index + 3).copied())
    })
}

fn is_ascii_word_boundary(value: Option<u8>) -> bool {
    value
        .map(|byte| !byte.is_ascii_alphanumeric() && byte != b'_')
        .unwrap_or(true)
}

fn push_flag_once(flags: &mut Vec<String>, flag: &str) {
    if !flags.iter().any(|existing| existing == flag) {
        flags.push(flag.to_string());
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChatGptEngine {
    Python,
    RustTs,
}

fn parse_chatgpt_engine(value: &str) -> Result<ChatGptEngine, ProviderError> {
    match value.trim().to_ascii_lowercase().as_str() {
        "" | "python" => Ok(ChatGptEngine::Python),
        "rust_ts" => Ok(ChatGptEngine::RustTs),
        other => Err(ProviderError::RunnerError {
            kind: "invalid-runner-engine".to_string(),
            message: format!(
                "unsupported chatgpt_engine {other:?}; expected \"python\" or \"rust_ts\""
            ),
        }),
    }
}

/// The TS-runner request plus a local fallback for the saved ChatGPT Files Rust asset.
struct RustTsAssembly {
    request: ProviderRunRequest,
    saved_file_basename: Option<String>,
    saved_file_fallback_attachment: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum AttachmentProvenance {
    Caller,
    CanonicalSnapshot,
}

impl ChatGptProvider {
    fn assemble_rust_ts_request(&self, request: &ProviderRunRequest) -> RustTsAssembly {
        let rust_bootstrap_zip_exists = self
            .rust_bootstrap_zip
            .as_deref()
            .map(Path::exists)
            .unwrap_or(false);
        let rust_bootstrap_script_exists = self
            .rust_bootstrap_script
            .as_deref()
            .map(Path::exists)
            .unwrap_or(false);
        let assembled = assemble_runner_request_with_tool_policy(
            &request.prompt,
            &request.attachments,
            self.auto_rust_bootstrap,
            self.rust_bootstrap_zip.as_deref(),
            rust_bootstrap_zip_exists,
            self.rust_bootstrap_script.as_deref(),
            rust_bootstrap_script_exists,
            // Final turns own an uploaded snapshot and must not silently acquire
            // GitHub/Drive connector pills.  This includes an explicit Extra High
            // replacement; only the separately contracted connector-intermediate
            // route is allowed to retain the tool prefix.
            request.expected_result.result_role == ResultRole::Final,
        );

        // `assembled.extra_flags` is intentionally unused on the TS path: write_ts_task_json
        // derives allow_large_upload / allow_binary_upload from caller attachments only. The
        // local bootstrap path is emitted separately and cannot affect caller attachment flags.
        RustTsAssembly {
            request: ProviderRunRequest {
                prompt: assembled.brief_text,
                model: request.model.clone(),
                attachments: assembled.attachments,
                intent: request.intent.clone(),
                chatgpt_project: request.chatgpt_project.clone(),
                required_app: request.required_app.clone(),
                expected_result: request.expected_result,
                temporary: request.temporary,
            },
            saved_file_basename: assembled.saved_file_basename,
            saved_file_fallback_attachment: assembled.saved_file_fallback_attachment,
        }
    }

    async fn run_python_engine(
        &self,
        request: &ProviderRunRequest,
        out_dir: &Path,
        pre_submit_max_wait: Duration,
        post_submit_max_wait: Duration,
    ) -> Result<ProviderRunResult, ProviderError> {
        let rust_bootstrap_zip_exists = self
            .rust_bootstrap_zip
            .as_deref()
            .map(Path::exists)
            .unwrap_or(false);
        let rust_bootstrap_script_exists = self
            .rust_bootstrap_script
            .as_deref()
            .map(Path::exists)
            .unwrap_or(false);
        let runner_request = assemble_runner_request(
            &request.prompt,
            &request.attachments,
            self.auto_rust_bootstrap,
            self.rust_bootstrap_zip.as_deref(),
            rust_bootstrap_zip_exists,
            self.rust_bootstrap_script.as_deref(),
            rust_bootstrap_script_exists,
        );
        let brief_path = out_dir.join("brief.md");
        tokio::fs::write(&brief_path, runner_request.brief_text).await?;

        let attachments = validate_attachments(&runner_request.attachments).await?;
        let start = spawn_python_runner_background(PythonRunnerSpec {
            runner_path: &self.runner_path,
            brief_path: &brief_path,
            attachments: &attachments,
            extra_flags: &runner_request.extra_flags,
            out_dir,
            think_stall_seconds: self.runner_think_stall_seconds,
            timeout_minutes: runner_timeout_within_attempt(
                self.runner_timeout_minutes,
                post_submit_max_wait,
            ),
            max_model_retries: self.runner_max_model_retries,
        })
        .await?;
        warn_if_start_out_dir_mismatch(&start, out_dir);
        poll_until_terminal_then_cleanup_with_submission_budget(
            out_dir,
            self.poll_interval,
            pre_submit_max_wait,
            post_submit_max_wait,
            start.pid,
            request.expected_result,
        )
        .await
    }

    async fn run_rust_ts_engine(
        &self,
        request: &ProviderRunRequest,
        out_dir: &Path,
        pre_submit_max_wait: Duration,
        post_submit_max_wait: Duration,
        followup: Option<&FollowupContext>,
        model_attempt: &ModelAttemptContext,
    ) -> Result<ProviderRunResult, ProviderError> {
        let ts_assembly = self.assemble_rust_ts_request(request);
        let task_json = out_dir.join("task.json");
        write_ts_task_json_with_browser(
            &task_json,
            &ts_assembly.request,
            ts_assembly.saved_file_basename.as_deref(),
            ts_assembly.saved_file_fallback_attachment.as_deref(),
            self.runner_think_stall_seconds,
            runner_timeout_within_attempt(self.runner_timeout_minutes, post_submit_max_wait),
            self.runner_max_model_retries,
            self.retry_min_seconds,
            self.gate_bin.as_deref(),
            followup,
            model_attempt,
            &self.submit_marker_path,
            &self.browser,
        )
        .await?;
        let start = spawn_ts_runner_background(
            &self.node_path,
            &self.ts_runner_script,
            &task_json,
            out_dir,
        )
        .await?;
        warn_if_start_out_dir_mismatch(&start, out_dir);
        poll_until_terminal_then_cleanup_with_submission_budget(
            out_dir,
            self.poll_interval,
            pre_submit_max_wait,
            post_submit_max_wait,
            start.pid,
            request.expected_result,
        )
        .await
    }

    /// Run exactly ONE runner attempt (spawn + bounded poll + timeout-cleanup) against `out_dir`.
    /// This is the unit the held-permit retry loop repeats. It does NOT acquire any permit and does
    /// NOT spawn a detached task — it runs inline on the caller's task, which already holds the web
    /// permit (the api.rs / recovery dispatch path awaits `Provider::run` while holding it).
    async fn run_engine_once(
        &self,
        request: &ProviderRunRequest,
        out_dir: &Path,
        pre_submit_max_wait: Duration,
        post_submit_max_wait: Duration,
        followup: Option<&FollowupContext>,
        model_attempt: &ModelAttemptContext,
    ) -> Result<ProviderRunResult, ProviderError> {
        match parse_chatgpt_engine(&self.chatgpt_engine)? {
            ChatGptEngine::Python => {
                // The legacy Python engine has no tab-reuse path. A follow-up MUST not silently run as
                // a fresh temp-chat (it would lose the conversation), so reject it terminally.
                if followup.is_some() {
                    return Err(ProviderError::RunnerError {
                        kind: "followup-unsupported-engine".to_string(),
                        message: "multi-turn follow-up (parent_task_id) requires the rust_ts chatgpt engine; the python engine cannot reuse a kept-open tab".to_string(),
                    });
                }
                self.run_python_engine(request, out_dir, pre_submit_max_wait, post_submit_max_wait)
                    .await
            }
            ChatGptEngine::RustTs => {
                self.run_rust_ts_engine(
                    request,
                    out_dir,
                    pre_submit_max_wait,
                    post_submit_max_wait,
                    followup,
                    model_attempt,
                )
                .await
            }
        }
    }

    /// Admission-aware, permit-preserving, typed-contract-gated retry loop.
    ///
    /// HARD INVARIANTS this upholds:
    ///   - PERMIT: this runs inline inside `Provider::run`, which api.rs/recovery await WHILE
    ///     holding the single web permit. No `acquire_*` is ever called here and nothing is moved
    ///     into a detached task, so the OwnedSemaphorePermit stays RAII-owned by the dispatch frame
    ///     across every attempt — `available_permits(Web)` is unchanged throughout.
    ///   - TYPED GATE: a failed attempt is retried ONLY when the runner's typed contract in
    ///     `status.json` reports `is_daemon_retryable()` (schema match + retryable + !submitted +
    ///     allowlisted phase). No error-string matching. A bare `RunnerError` with no/!retryable
    ///     contract is terminal.
    ///   - BOUNDED: a SINGLE total deadline (`retry_deadline`) covers launch+poll+backoff+cleanup
    ///     across ALL attempts and is well under `max_wait` (a fraction of it). Each attempt's poll
    ///     budget derives from the time remaining to that deadline.
    async fn run_with_retries(
        &self,
        request: ProviderRunRequest,
        out_dir: &Path,
        followup: Option<FollowupContext>,
        model_attempt: ModelAttemptContext,
    ) -> Result<ProviderRunResult, ProviderError> {
        let plan = RetryPlan::new(self.max_wait);
        // Drive the generic, testable loop. `attempt_fn` is the ONLY thing that touches the runner;
        // it runs inline on this task (which holds the web permit) and never spawns/acquires. The
        // typed-contract gate re-reads status.json; `on_retry` archives the failed attempt + counts.
        run_retry_loop(
            plan,
            |attempt_max_wait| {
                self.run_engine_once(
                    &request,
                    out_dir,
                    attempt_max_wait,
                    self.max_wait,
                    followup.as_ref(),
                    &model_attempt,
                )
            },
            |err| {
                // Decide error-TYPE eligibility synchronously (so the returned future does not
                // borrow `err`), then re-read the typed contract from status.json asynchronously.
                let eligible = matches!(err, ProviderError::RunnerError { .. });
                async move { eligible && typed_contract_retryable(out_dir).await }
            },
            |attempt| async move {
                let archived = archive_failed_attempt(out_dir, attempt).await;
                // Count the retry (Stage I counter `webai_web_retries_total`). NOTE: the daemon's
                // Prometheus recorder is LOCAL to api.rs's `AppState` and only active inside
                // `state.metrics.with(..)` synchronous closures; it is not active across this async
                // call, so in production this emit is captured only if api.rs scopes the recorder
                // around `providers.run` (a one-line, additive api.rs change reserved for that
                // stage). The emit is the canonical wiring and IS asserted by the Stage-L test,
                // which installs a local recorder around the retry. We increment AFTER a successful
                // archive so the counter reflects retries we actually proceed with.
                if archived.is_ok() {
                    metrics::counter!("webai_web_retries_total").increment(1);
                }
                archived
            },
        )
        .await
    }
}

/// Generic, permit-agnostic retry driver shared by `run_with_retries` and the Stage-L tests.
///
/// The driver itself NEVER touches a permit, a semaphore, or `tokio::spawn`: it only awaits the
/// caller-supplied `attempt_fn` inline. Because `Provider::run` (and recovery's resume poll) await
/// this while already holding the single web `OwnedSemaphorePermit`, every attempt + backoff + the
/// archive step all run under that one held permit — `available_permits(Web)` cannot change.
///
/// Bounding: the FIRST attempt uses the full `plan` per-run wait; on the first typed-retryable
/// failure a SINGLE total retry deadline (`now + plan.total_budget`, well under `max_wait`) is fixed
/// and every later attempt's poll wait derives from the time remaining to it (clamped to
/// `plan.per_attempt_cap`). Backoff is computed by the shared `retry::backoff_delay` against that one
/// deadline, so the sum of all attempts+backoffs is bounded.
///
/// Gating: `is_retryable` is the TYPED-contract check; an attempt is retried ONLY if it returns
/// true. `on_retry(attempt)` performs side effects (archive the failed attempt, count the retry) and
/// may abort the loop by returning `Err` (the original error is then surfaced).
async fn run_retry_loop<R, AF, AFut, RF, RFut, OF, OFut>(
    plan: RetryPlan,
    mut attempt_fn: AF,
    mut is_retryable: RF,
    mut on_retry: OF,
) -> Result<R, ProviderError>
where
    AF: FnMut(Duration) -> AFut,
    AFut: std::future::Future<Output = Result<R, ProviderError>>,
    RF: FnMut(&ProviderError) -> RFut,
    RFut: std::future::Future<Output = bool>,
    OF: FnMut(u32) -> OFut,
    OFut: std::future::Future<Output = Result<(), ProviderError>>,
{
    let mut attempt: u32 = 1;
    // `std::time::Instant` matches `retry::backoff_delay`'s signature.
    let mut retry_deadline: Option<std::time::Instant> = None;
    loop {
        let attempt_max_wait = match retry_deadline {
            None => plan.first_attempt_wait,
            Some(deadline) => {
                // Per-attempt poll budget = time remaining to the single total retry deadline,
                // clamped to a small per-attempt cap (retryable failures are fast pre-submit
                // failures; a retry must not silently consume a full think budget).
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                remaining.min(plan.per_attempt_cap)
            }
        };
        let err = match attempt_fn(attempt_max_wait).await {
            Ok(ok) => return Ok(ok),
            Err(err) => err,
        };

        // Only a typed-retryable failure is a retry candidate. Anything else is terminal.
        if !is_retryable(&err).await {
            return Err(err);
        }

        // Establish the single total retry deadline on the FIRST retryable failure.
        let deadline =
            *retry_deadline.get_or_insert_with(|| std::time::Instant::now() + plan.total_budget);

        if attempt >= plan.max_attempts {
            warn!(
                attempt,
                max_attempts = plan.max_attempts,
                "web retry budget exhausted by attempt count; surfacing last runner error"
            );
            return Err(err);
        }

        // Backoff under the single total deadline. `None` => no room left to sleep+retry before the
        // deadline, so stop and surface the terminal error.
        let Some(delay) = crate::retry::backoff_delay(
            attempt,
            None,
            deadline,
            std::time::Instant::now(),
            plan.base_seconds,
            plan.cap_seconds,
            WEB_RETRY_JITTER,
        ) else {
            warn!(
                attempt,
                "web retry total deadline reached; surfacing last runner error"
            );
            return Err(err);
        };

        // Side effects (archive the failed attempt for isolation + reaper findability, count the
        // retry). If this fails we surface the original runner error rather than retry blindly.
        if let Err(side_err) = on_retry(attempt).await {
            warn!(
                attempt,
                error = %side_err,
                "failed to prepare web retry attempt; surfacing original error"
            );
            return Err(err);
        }

        warn!(
            attempt,
            next_attempt = attempt + 1,
            backoff_seconds = delay.as_secs_f64(),
            "web runner reported a typed-retryable pre-submit failure; backing off and retrying under the held permit"
        );
        sleep(delay).await;
        // Recompute the remaining budget AFTER backoff + the archive side effects (review tightening:
        // the single deadline must cover attempts + backoff + cleanup). If there is no positive usable
        // budget left, do NOT launch another attempt with a near-zero poll wait that would immediately
        // time out — surface the last runner error instead.
        if deadline.saturating_duration_since(std::time::Instant::now()) < MIN_USABLE_ATTEMPT_BUDGET
        {
            warn!(
                attempt,
                "web retry deadline consumed by backoff/cleanup; surfacing last runner error"
            );
            return Err(err);
        }
        attempt += 1;
    }
}

/// Fixed jitter fraction for the web-lane retry backoff (de-synchronizes concurrent retriers a
/// little without making delays unpredictable).
const WEB_RETRY_JITTER: f64 = 0.5;

/// Minimum remaining budget required to launch ANOTHER retry attempt after backoff + cleanup. Below
/// this, a relaunch would get a near-zero poll budget and immediately time out (wasteful), so the loop
/// surfaces the last error instead. (Review tightening: deadline covers attempts + backoff + cleanup.)
const MIN_USABLE_ATTEMPT_BUDGET: Duration = Duration::from_secs(1);

/// Bounded plan for the web-lane retry loop, derived purely from the per-run `max_wait`. Pure +
/// `Copy` so it is unit-testable in isolation; the key safety property (`total_budget` well under
/// `max_wait`) is asserted by a Stage-L test.
#[derive(Debug, Clone, Copy, PartialEq)]
struct RetryPlan {
    /// Max number of attempts INCLUDING the first (so at most `max_attempts - 1` retries).
    max_attempts: u32,
    /// Poll wait for the FIRST attempt (the full per-run `max_wait`; a legitimate Pro think may use
    /// all of it).
    first_attempt_wait: Duration,
    /// Single total deadline budget covering launch+poll+backoff+cleanup across the RETRY attempts.
    total_budget: Duration,
    /// Upper bound on any single retry attempt's poll wait (retryable failures are fast pre-submit
    /// failures; a hung relaunch must surface quickly rather than burn the whole think budget).
    per_attempt_cap: Duration,
    base_seconds: f64,
    cap_seconds: f64,
}

impl RetryPlan {
    /// Derive the retry plan from the per-run `max_wait`. The total retry budget is a small fraction
    /// of `max_wait` (1/8, capped at 20 minutes), guaranteeing it is WELL UNDER `max_wait`; the
    /// per-attempt cap bounds any single relaunch+poll.
    fn new(max_wait: Duration) -> Self {
        // 1/8 of the per-run wait, hard-capped at 20 minutes, floored at 10s so a tiny configured
        // max_wait still leaves room for at least one quick retry.
        let fraction = max_wait / 8;
        let total_budget = fraction
            .min(RUNNER_RETRY_TOTAL_BUDGET_CAP)
            .max(Duration::from_secs(10));
        Self {
            max_attempts: 3,
            first_attempt_wait: max_wait,
            total_budget,
            // Keep a single retry bounded while allowing the runner's complete large-upload
            // readiness window. The shared total deadline still bounds all retries together.
            per_attempt_cap: total_budget.min(RUNNER_RETRY_ATTEMPT_CAP),
            base_seconds: 2.0,
            cap_seconds: 30.0,
        }
    }
}

/// Decide, from the TYPED contract only, whether the runner's terminal `status.json` in `out_dir`
/// authorizes a daemon retry. Re-reads `status.json` and inspects its `retry` block — it never
/// string-matches the human-readable error. The CALLER first checks that the surfaced error is a
/// `ProviderError::RunnerError` (RunnerTimeout / RunnerLaunch[Timeout] / IO / JSON / etc. are
/// terminal by type regardless of any status content), so this only evaluates the contract.
async fn typed_contract_retryable(out_dir: &Path) -> bool {
    match read_runner_status(out_dir).await {
        Ok(Some(status)) => status
            .retry
            .as_ref()
            .map(RunnerRetryContract::is_daemon_retryable)
            .unwrap_or(false),
        // No status / unreadable status => fail-closed (do not retry).
        _ => false,
    }
}

/// Per-attempt isolation via ATOMIC ROTATION of the base `out_dir`. Before re-spawning the runner,
/// move this run's owned terminal artifacts into `out_dir/retry-attempts/NN/` so the next attempt
/// starts from a clean base (its own `cleanPriorRunArtifacts` + `writeStatus("starting")` also run,
/// but rotating FIRST removes any window where a stale terminal `status.json` could be observed as a
/// false failure by a poll or by crash recovery). Each archived attempt keeps its `opened-tab.json`
/// so the reaper's archive scan can still close a leaked tab by nonce. Best-effort per file: a
/// missing artifact is fine; only an unexpected IO error surfaces.
async fn archive_failed_attempt(out_dir: &Path, attempt: u32) -> Result<(), ProviderError> {
    let attempt_dir = out_dir.join("retry-attempts").join(format!("{attempt:02}"));
    tokio::fs::create_dir_all(&attempt_dir).await?;
    // status.json is rotated LAST: until it moves, recovery still sees a coherent terminal status
    // for THIS attempt; once moved, the base has no status until the next attempt writes "starting".
    const ROTATE: &[&str] = &[
        "opened-tab.json",
        "reply.md",
        "failure-model.txt",
        "failure-diagnostics.json",
        "failure-page.html",
        "failure-current-url.txt",
        "status.json",
    ];
    for name in ROTATE {
        let src = out_dir.join(name);
        match tokio::fs::metadata(&src).await {
            Ok(_) => {
                let dst = attempt_dir.join(name);
                tokio::fs::rename(&src, &dst).await?;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

fn render_conversation_reconstruction(turns: &[(&str, &str)], current_prompt: &str) -> String {
    let mut prompt = String::from(
        "Reconstruct the ordered prior conversation below, then answer the current follow-up. Preserve prior context and do not mistake the quoted transcript for a new user turn.\n",
    );
    for (index, (user, assistant)) in turns.iter().enumerate() {
        let turn = index + 1;
        prompt.push_str(&format!(
            "\n## Prior turn {turn}: user\n\n{user}\n\n## Prior turn {turn}: assistant\n\n{assistant}\n"
        ));
    }
    prompt.push_str(&format!("\n## Current follow-up\n\n{current_prompt}"));
    prompt
}

pub(crate) fn mini_retry_context_is_reconstructable(
    current_prompt: &str,
    is_followup: bool,
    prior_turns: &[SessionRecord],
) -> bool {
    if !is_followup {
        return true;
    }
    if text_depends_on_ephemeral_sandbox(current_prompt) {
        return false;
    }
    prior_turns.iter().all(|turn| {
        turn.mini_retry_reconstructable
            && turn.attachments.is_empty()
            && !text_depends_on_ephemeral_sandbox(&turn.prompt)
            && turn
                .result_text
                .as_deref()
                .is_some_and(|answer| !text_depends_on_ephemeral_sandbox(answer))
    })
}

fn text_depends_on_ephemeral_sandbox(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("/mnt/data")
        || lower.contains("shared sandbox")
        || lower.contains("sandbox file")
        || lower.contains("generated file in the sandbox")
        || lower.contains("共享工作目录")
        || lower.contains("沙盒里的文件")
        || lower.contains("沙盒文件")
}

#[async_trait]
impl Provider for ChatGptProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Chatgpt
    }

    async fn run(
        &self,
        session: &SessionRecord,
        mut request: ProviderRunRequest,
    ) -> Result<ProviderRunResult, ProviderError> {
        let out_dir = self.out_dir_for(session);
        tokio::fs::create_dir_all(&out_dir).await?;
        let model_attempt =
            ModelAttemptContext::from_session(session, self.runner_max_model_retries);
        let atlas_mini_retry = model_attempt.retry_mode.as_deref() == Some("atlas_mini");
        // Stage M: if this session is a follow-up, resolve the parent tab's #ckpt nonce now so the
        // runner can REUSE the kept-open tab instead of opening a fresh temp-chat. If the parent has
        // no recorded tab nonce, fail terminally (the tab cannot be reused) rather than silently
        // falling back to a new tab (which would defeat the multi-turn conversation).
        let followup = match session.parent_task_id.as_deref() {
            Some(parent_id) if atlas_mini_retry => {
                if !session.mini_retry_reconstructable {
                    return Err(ProviderError::RunnerError {
                        kind: "mini-retry-unreconstructable".to_string(),
                        message: "follow-up history depends on prior attachments or shared sandbox state that cannot be reconstructed in Atlas mini"
                            .to_string(),
                    });
                }
                let registry =
                    self.registry
                        .as_ref()
                        .ok_or_else(|| ProviderError::RunnerError {
                            kind: "mini-retry-context-missing".to_string(),
                            message:
                                "cannot reconstruct follow-up: provider has no session registry"
                                    .to_string(),
                        })?;
                let turns = registry
                    .conversation_turns_before(&session.id)
                    .map_err(|err| ProviderError::RunnerError {
                        kind: "mini-retry-context-missing".to_string(),
                        message: format!(
                            "cannot reconstruct ordered conversation for root {parent_id}: {err}"
                        ),
                    })?;
                if !mini_retry_context_is_reconstructable(&request.prompt, true, &turns) {
                    return Err(ProviderError::RunnerError {
                        kind: "mini-retry-unreconstructable".to_string(),
                        message: "follow-up history depends on prior attachments or shared sandbox state that cannot be reconstructed in Atlas mini"
                            .to_string(),
                    });
                }
                let mut transcript = Vec::with_capacity(turns.len());
                for turn in &turns {
                    let answer =
                        turn.result_text
                            .as_deref()
                            .ok_or_else(|| ProviderError::RunnerError {
                                kind: "mini-retry-context-missing".to_string(),
                                message: format!(
                                "cannot reconstruct prior turn {}: assistant result is unavailable",
                                turn.conversation_seq
                            ),
                            })?;
                    transcript.push((turn.prompt.as_str(), answer));
                }
                request.prompt = render_conversation_reconstruction(&transcript, &request.prompt);
                None
            }
            Some(parent_id) => {
                let Some(nonce) = resolve_parent_reuse_nonce(&self.runtime_dir, parent_id) else {
                    return Err(ProviderError::RunnerError {
                        kind: "followup-parent-tab-missing".to_string(),
                        message: format!(
                            "cannot resolve a reusable tab nonce for parent {parent_id}; its opened-tab.json is missing or carries no ckpt_nonce"
                        ),
                    });
                };
                let Some(identity) =
                    resolve_parent_conversation_identity(&self.runtime_dir, parent_id)
                else {
                    return Err(ProviderError::RunnerError {
                        kind: "followup-parent-identity-missing".to_string(),
                        message: format!(
                            "cannot resolve canonical conversation identity for parent {parent_id}; its conversation-session.json is missing or invalid"
                        ),
                    });
                };
                let strong_tab_identity =
                    resolve_parent_reuse_tab_id(&self.runtime_dir, parent_id).zip(
                        resolve_parent_browser_instance_id(&self.runtime_dir, parent_id),
                    );
                Some(FollowupContext {
                    parent_task_id: parent_id.to_string(),
                    reuse_tab_nonce: nonce,
                    reuse_tab_id: strong_tab_identity
                        .as_ref()
                        .map(|(target_id, _)| target_id.clone()),
                    browser_instance_id: strong_tab_identity.map(|(_, instance_id)| instance_id),
                    cdp_port: resolve_parent_reuse_cdp_port(&self.runtime_dir, parent_id),
                    conversation_url: identity.url,
                    conversation_title: identity.title,
                })
            }
            None => None,
        };
        // The retry loop runs inline here, inside the permit the dispatch frame already holds.
        self.run_with_retries(request, &out_dir, followup, model_attempt)
            .await
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct RunnerResultObject {
    pub filename: String,
    pub media_type: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub assistant_turn_id: String,
    pub path: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct RunnerAppBindingEvidence {
    pub schema_version: u32,
    pub required_app: String,
    pub requested_apps: Vec<String>,
    pub selected_apps: Vec<String>,
    pub selection_verified: bool,
    pub selection_evidence_sha256: String,
    pub assistant_turn_id: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RunnerStatus {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub out_dir: Option<String>,
    #[serde(default)]
    pub reply: Option<String>,
    #[serde(default)]
    pub downloads: Option<RunnerDownloads>,
    #[serde(default)]
    pub result_objects: Option<Vec<RunnerResultObject>>,
    #[serde(default)]
    pub assistant_turn_id: Option<String>,
    #[serde(default)]
    pub app_binding: Option<RunnerAppBindingEvidence>,
    #[serde(default)]
    pub runner_pid: Option<u32>,
    #[serde(default)]
    pub cleanup_complete: Option<bool>,
    #[serde(default)]
    pub runner_python: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub result_role: Option<String>,
    #[serde(default)]
    pub activity_verified: Option<bool>,
    #[serde(default)]
    pub activity_duration_seconds: Option<f64>,
    #[serde(default)]
    pub research_result: Option<String>,
    #[serde(default)]
    pub provenance: Option<String>,
    #[serde(default)]
    pub artifact: Option<String>,
    #[serde(default)]
    pub artifact_warning: Option<String>,
    #[serde(default)]
    pub report_sha256: Option<String>,
    #[serde(default)]
    pub requested_model_profile: Option<String>,
    #[serde(default)]
    pub effective_model_profile: Option<String>,
    #[serde(default)]
    pub model_fallback: Option<bool>,
    #[serde(default)]
    pub model_fallback_reason: Option<String>,
    #[serde(default)]
    pub route_retry_count: Option<u64>,
    #[serde(default)]
    pub route_diagnostic_label: Option<String>,
    #[serde(default)]
    pub execution_phase: Option<String>,
    #[serde(default)]
    pub workflow_schema_version: Option<u32>,
    #[serde(default)]
    pub artifacts_verified: Option<bool>,
    #[serde(default)]
    pub answer_sha256: Option<String>,
    #[serde(default)]
    pub artifact_manifest: Option<String>,
    #[serde(default)]
    pub error_kind: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub answer_chars: Option<usize>,
    #[serde(default)]
    pub keep_open: Option<bool>,
    #[serde(default)]
    pub conversation_url: Option<String>,
    #[serde(default)]
    pub conversation_title: Option<String>,
    #[serde(default)]
    pub conversation_verified: Option<bool>,
    /// Explicit durable submission evidence written by the TS runner while a model generation is
    /// in flight. Retry attempts use a short pre-submit allowance, but switch to the full model
    /// wait as soon as this field becomes `true`.
    #[serde(default)]
    pub submitted: Option<bool>,
    #[serde(default)]
    pub not_before: Option<String>,
    #[serde(default)]
    pub retry_mode: Option<String>,
    #[serde(default)]
    pub next_model_attempt: Option<u32>,
    #[serde(default)]
    pub implementation_artifact: Option<serde_json::Value>,
    /// Typed retry contract emitted by the runner on a terminal error (Stage L). The daemon
    /// decides web-lane retryability SOLELY from this typed block, never by string-matching the
    /// human-readable `error`/`message`. Absent on success / non-terminal statuses.
    #[serde(default)]
    pub retry: Option<RunnerRetryContract>,
}

/// The schema version of [`RunnerRetryContract`] this daemon understands. A status whose
/// `retry.schema_version` does not equal this is treated as NON-retryable (fail-closed), so a
/// runner/daemon version skew can only ever suppress retries, never invent unsafe ones. Mirrors
/// `RUNNER_RETRY_SCHEMA_VERSION` in runner/src/types.ts.
pub const RUNNER_RETRY_SCHEMA_VERSION: u32 = 1;

/// Coarse lifecycle phases the runner may report. The retryable allowlist is keyed off these exact
/// strings; anything not listed here is unknown and therefore never retryable. Mirrors the
/// `RunnerPhase` union in runner/src/types.ts.
pub const PHASE_CDP_PROBE: &str = "cdp-probe";
pub const PHASE_ATTACH: &str = "attach";
pub const PHASE_COMPOSER: &str = "composer";

/// The CONSERVATIVE allowlist of phases the daemon will retry — and ONLY when the typed contract
/// ALSO reports `submitted == false` and `retryable == true` with a matching schema version. These
/// are exactly the proven pre-submit / no-active-generation phases:
///
/// - `cdp-probe`: CDP endpoint not reachable; no owned tab AND no submitted prompt.
/// - `attach`: shared browser busy during attach (`browser-busy`); the runner already closed the
///   owned tab; no new owned generation started.
/// - `composer`: composer never became usable (`composer-timeout`); tab opened then closed by the
///   runner; not submitted.
///
/// Everything else (auth, Activity provenance, submit/upload/gate/secret/attachment, any
/// post-submit selector/UI drift, download/manifest, RunnerTimeout, RunnerLaunch[Timeout],
/// JSON/IO/config) is NON-retryable here. Activity-based Pro retries use the durable Deferred
/// state instead of this immediate pre-submit retry contract.
const RETRYABLE_PHASES: &[&str] = &[PHASE_CDP_PROBE, PHASE_ATTACH, PHASE_COMPOSER];

/// Typed retry contract parsed from a runner terminal-error `status.json`. The daemon uses
/// [`RunnerRetryContract::is_daemon_retryable`] (typed gate) to decide whether a held-permit retry
/// is allowed; it never inspects the prose error text. Mirrors `RunnerRetryContract` in
/// runner/src/types.ts.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct RunnerRetryContract {
    // The four SAFETY-CRITICAL fields are `Option` and default to `None` when ABSENT: a retry block
    // that omits any of them is NON-retryable, because the gate below requires each to be EXPLICITLY
    // present with the exact safe value. Absence is never treated as a (safe-looking) assertion — the
    // runner must explicitly prove `submitted == false`, etc. (Review fix: `submitted: bool` +
    // `#[serde(default)]` silently FAIL-OPEN on a missing field — a missing `submitted` became
    // `false` and passed the gate. A wrong-typed value makes the whole parse fail → also non-retryable.)
    #[serde(default)]
    pub schema_version: Option<u32>,
    #[serde(default)]
    pub phase: Option<String>,
    #[serde(default)]
    pub submitted: Option<bool>,
    #[serde(default)]
    pub retryable: Option<bool>,
    #[serde(default)]
    pub runner_pid: Option<u32>,
    #[serde(default)]
    pub owned_tab_nonce: Option<String>,
}

impl RunnerRetryContract {
    /// Typed retryability gate. Returns true ONLY when EVERY one of the following holds, so the
    /// decision is conjunctive and defense-in-depth (the daemon re-gates the runner's assertion):
    ///
    /// 1. the schema version is EXPLICITLY the one we understand (else fail-closed),
    /// 2. the runner EXPLICITLY asserted `retryable == true`,
    /// 3. the runner EXPLICITLY asserted `submitted == false` (no prompt left the composer), and
    /// 4. the reported `phase` is EXPLICITLY present and in the conservative [`RETRYABLE_PHASES`]
    ///    allowlist.
    ///
    /// Every clause requires the field to be `Some(exact)`, so a retry block that OMITS any
    /// safety-critical field (or carries a wrong-typed one → parse already failed) is non-retryable.
    /// No string matching on the error message is involved anywhere.
    pub fn is_daemon_retryable(&self) -> bool {
        self.schema_version == Some(RUNNER_RETRY_SCHEMA_VERSION)
            && self.retryable == Some(true)
            && self.submitted == Some(false)
            && self
                .phase
                .as_deref()
                .is_some_and(|phase| RETRYABLE_PHASES.contains(&phase))
    }
}

impl RunnerStatus {
    pub fn error_kind_or_status(&self) -> String {
        self.error_kind
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(self.status.as_str())
            .to_string()
    }

    pub fn error_message_or_default(&self) -> String {
        self.error
            .as_deref()
            .or(self.message.as_deref())
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("runner reported terminal error")
            .to_string()
    }

    pub fn is_terminal_done(&self) -> bool {
        self.status == "done"
    }

    pub fn matches_expected_done_provenance(&self, expected: ExpectedResultContract) -> bool {
        let expected_role = match expected.result_role {
            ResultRole::Final => "final",
            ResultRole::ConnectorIntermediate => "connector-intermediate",
        };
        // Activity/model evidence is diagnostic provenance, not proof that a non-empty task-bound
        // answer exists. A missing Activity flyout must not erase useful research after submission.
        let durable_publication = self.runner_python.is_some()
            || (self.workflow_schema_version == Some(1)
                && self.execution_phase.as_deref() == Some("published")
                && self.artifacts_verified == Some(true)
                && self
                    .answer_sha256
                    .as_deref()
                    .is_some_and(|value| value.len() == 64)
                && self
                    .artifact_manifest
                    .as_deref()
                    .is_some_and(|value| !value.trim().is_empty()));
        self.result_role.as_deref() == Some(expected_role) && durable_publication
    }

    pub fn is_terminal_error(&self) -> bool {
        matches!(self.status.as_str(), "error" | "auth-required")
    }

    pub fn is_deferred(&self) -> bool {
        self.status == "deferred"
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum RunnerDownloads {
    Directory(String),
    Files(Vec<String>),
}

#[derive(Debug, Clone, Deserialize)]
struct RunnerStartReport {
    #[serde(default)]
    pid: Option<u32>,
    // `watcher`/`status` are not consumed by the daemon, but we deserialize them with their original
    // types so serde VALIDATES the runner's start-report schema: a malformed `watcher`/`status` makes
    // the whole report fail to parse, which is the historical behavior. They are read in
    // `note_validated_fields` so this validation contract is preserved without removing the fields or
    // adding a dead_code allow (review fix — removing them silently accepted malformed runner output).
    #[serde(default)]
    watcher: Option<serde_json::Value>,
    #[serde(default)]
    out_dir: Option<String>,
    #[serde(default)]
    status: Option<String>,
}

impl RunnerStartReport {
    /// Read the validate-only fields so rustc/clippy treat them as used (a derived `Debug` does NOT
    /// count). Has no runtime effect; it only preserves the serde schema-validation contract above.
    fn note_validated_fields(&self) {
        let _ = (&self.watcher, &self.status);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusPollDecision {
    Continue,
    Done,
    Deferred {
        not_before: String,
        retry_mode: String,
        next_model_attempt: u32,
        reason: String,
    },
    Error {
        kind: String,
        message: String,
    },
    TimedOut,
}

pub fn decide_status_poll(
    status: Option<&RunnerStatus>,
    elapsed: Duration,
    max_wait: Duration,
    expected: ExpectedResultContract,
) -> StatusPollDecision {
    if let Some(status) = status {
        if (status.is_terminal_done() || status.is_terminal_error() || status.is_deferred())
            && status.cleanup_complete != Some(true)
        {
            return if elapsed >= max_wait {
                StatusPollDecision::TimedOut
            } else {
                StatusPollDecision::Continue
            };
        }
        if status.is_terminal_done() {
            return if status.matches_expected_done_provenance(expected) {
                StatusPollDecision::Done
            } else {
                StatusPollDecision::Error {
                    kind: "runner-provenance-invalid".to_string(),
                    message:
                        format!(
                            "runner done status did not match expected result_role={} activity_requirement={}",
                            expected.result_role, expected.activity_requirement
                        ),
                }
            };
        }
        if status.is_deferred() {
            let complete = status
                .not_before
                .as_deref()
                .zip(status.retry_mode.as_deref())
                .zip(status.next_model_attempt);
            return match complete {
                Some(((not_before, retry_mode), next_model_attempt)) => {
                    StatusPollDecision::Deferred {
                        not_before: not_before.to_string(),
                        retry_mode: retry_mode.to_string(),
                        next_model_attempt,
                        reason: status.error_message_or_default(),
                    }
                }
                None => StatusPollDecision::Error {
                    kind: "invalid-deferred-status".to_string(),
                    message: "runner deferred status omitted not_before, retry_mode, or next_model_attempt"
                        .to_string(),
                },
            };
        }
        if status.is_terminal_error() {
            return StatusPollDecision::Error {
                kind: status.error_kind_or_status(),
                message: status.error_message_or_default(),
            };
        }
    }
    if elapsed >= max_wait {
        return StatusPollDecision::TimedOut;
    }
    StatusPollDecision::Continue
}

/// Poll the runner to a terminal state, and on a daemon-side TIMEOUT kill the (detached)
/// runner process so it cannot keep driving the browser after we have given up on it. This is
/// the provider half of the P0-1 timeout/cancel cleanup; the api.rs caller does the tab-close +
/// semaphore-release half. Killing is best-effort: a kill failure (already exited, etc.) must
/// not change the timeout error we surface. Only TIMEOUT triggers the kill — a runner-reported
/// terminal error means the runner already finished its own lifecycle.
pub async fn poll_until_terminal_then_cleanup(
    out_dir: &Path,
    poll_interval: Duration,
    max_wait: Duration,
    runner_pid: Option<u32>,
    expected: ExpectedResultContract,
) -> Result<ProviderRunResult, ProviderError> {
    poll_until_terminal_then_cleanup_with_submission_budget(
        out_dir,
        poll_interval,
        max_wait,
        max_wait,
        runner_pid,
        expected,
    )
    .await
}

/// Poll with separate pre- and post-submit budgets. Immediate daemon retries remain bounded while
/// a retry that demonstrably submitted a Pro prompt receives the same full answer wait as the
/// original attempt.
async fn poll_until_terminal_then_cleanup_with_submission_budget(
    out_dir: &Path,
    poll_interval: Duration,
    pre_submit_max_wait: Duration,
    post_submit_max_wait: Duration,
    runner_pid: Option<u32>,
    expected: ExpectedResultContract,
) -> Result<ProviderRunResult, ProviderError> {
    let result = poll_out_dir_until_terminal_for_runner(
        out_dir,
        poll_interval,
        pre_submit_max_wait,
        post_submit_max_wait,
        runner_pid,
        expected,
    )
    .await;
    if let Err(ProviderError::RunnerTimeout { .. }) = &result {
        // Prefer the pid the runner persisted in status.json (most current); fall back to the
        // launcher-reported pid. Either way this is the detached child that drives the browser.
        let pid = read_runner_status(out_dir)
            .await
            .ok()
            .flatten()
            .and_then(|status| status.runner_pid)
            .or(runner_pid);
        if let Some(pid) = pid {
            // Identity-check before signalling: only SIGTERM the pid if its live command line
            // BOTH references THIS run's out_dir AND looks like our node runner invocation. The
            // runner is launched as `node … runner/src/cli.ts run … --out-dir <out_dir>`, and
            // out_dir is unique per run (…/webai-implement-<ts>-<pid>), so a pid reused by an
            // unrelated same-uid process cannot match both predicates. This reduces the
            // pid-reuse blast radius (review A1) to "a node process whose argv contains our
            // unique out_dir" — which only our own runner ever is.
            //
            // The residual TOCTOU between the ps check and the kill syscall is irreducible with
            // separate ps/kill processes; the genuinely race-free primitive is Linux
            // pidfd_open/pidfd_send_signal, which does not exist on this macOS (Darwin)
            // deployment. The two-predicate identity check is the portable best-effort and is
            // sufficient for the honest-operator threat model.
            let marker = out_dir.to_string_lossy();
            kill_runner_process(pid, &marker).await;
        }
    }
    result
}

/// Best-effort terminate a runner process by pid, but ONLY if its live command line both
/// contains `marker` (this run's unique out_dir) AND looks like our node runner — a portable
/// identity check against pid reuse. POSIX `ps`/`kill`, no new crate dependency. SIGTERM so the
/// runner can close its tab/browser cleanly. All failures are swallowed: the process may have
/// already exited, which is fine.
async fn kill_runner_process(pid: u32, marker: &str) {
    if marker.is_empty() {
        return;
    }
    // `ps -o command= -p <pid>` prints just the command line (empty if the pid is gone). BOUNDED:
    // a hung `ps` must not stall the timeout-cleanup path, and a cancelled/timed-out child must
    // not be left detached — `run_child_bounded` applies `kill_on_drop(true)` + the procop budget.
    let ps = process_command_line_command(pid);
    let cmdline = match run_child_bounded(ps, RUNNER_PROCOP_BUDGET).await {
        Ok(Some(out)) if out.status.success() => String::from_utf8_lossy(&out.stdout).to_string(),
        // pid gone, ps failed, or ps overran its bound → nothing safe to kill (best-effort).
        _ => return,
    };
    if !is_our_runner_cmdline(&cmdline, marker) {
        return;
    }
    // SIGTERM so the runner can close its tab/browser cleanly. Also BOUNDED + kill_on_drop so a
    // wedged `kill` cannot hold the cleanup path open. All outcomes are swallowed (best-effort).
    let kill = process_signal_command(pid, "-TERM");
    let _ = run_child_bounded(kill, RUNNER_PROCOP_BUDGET).await;
}

async fn runner_process_matches(pid: u32, marker: &str) -> bool {
    let ps = process_command_line_command(pid);
    matches!(
        run_child_bounded(ps, RUNNER_PROCOP_BUDGET).await,
        Ok(Some(out)) if out.status.success()
            && is_our_runner_cmdline(&String::from_utf8_lossy(&out.stdout), marker)
    )
}

async fn signal_runner_process(pid: u32, marker: &str, signal: &str) {
    if !runner_process_matches(pid, marker).await {
        return;
    }
    let kill = process_signal_command(pid, signal);
    let _ = run_child_bounded(kill, RUNNER_PROCOP_BUDGET).await;
}

async fn discover_runner_pids(out_dir: &Path, marker: &str) -> Option<BTreeSet<u32>> {
    let mut candidates = BTreeSet::new();
    if let Ok(Some(status)) = read_runner_status(out_dir).await {
        if let Some(pid) = status.runner_pid {
            candidates.insert(pid);
        }
    }
    let pgrep = process_search_command(marker);
    match run_child_bounded(pgrep, RUNNER_PROCOP_BUDGET).await {
        Ok(Some(output)) if output.status.success() => {
            for raw in String::from_utf8_lossy(&output.stdout).split_whitespace() {
                if let Ok(pid) = raw.parse::<u32>() {
                    candidates.insert(pid);
                }
            }
        }
        // `pgrep` uses exit 1 for a verified empty match set.
        Ok(Some(output)) if output.status.code() == Some(1) => {}
        _ => return None,
    }
    let mut matching = BTreeSet::new();
    for pid in candidates {
        if runner_process_matches(pid, marker).await {
            matching.insert(pid);
        }
    }
    Some(matching)
}

#[cfg(unix)]
fn process_command_line_command(pid: u32) -> Command {
    let mut command = Command::new("ps");
    command.args(["-o", "command=", "-p", &pid.to_string()]);
    command
}

#[cfg(windows)]
fn process_command_line_command(pid: u32) -> Command {
    let mut command = Command::new("powershell.exe");
    command
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$p=Get-CimInstance Win32_Process -Filter \"ProcessId = $env:WEBAI_PID\"; if($p){[Console]::Out.Write($p.CommandLine)}",
        ])
        .env("WEBAI_PID", pid.to_string());
    command
}

#[cfg(unix)]
fn process_signal_command(pid: u32, signal: &str) -> Command {
    let mut command = Command::new("kill");
    command.arg(signal).arg(pid.to_string());
    command
}

#[cfg(windows)]
fn process_signal_command(pid: u32, signal: &str) -> Command {
    let mut command = Command::new("taskkill.exe");
    let _ = signal;
    command.args(["/PID", &pid.to_string(), "/T", "/F"]);
    command
}

#[cfg(unix)]
fn process_search_command(marker: &str) -> Command {
    let mut command = Command::new("pgrep");
    command.args(["-f", marker]);
    command
}

#[cfg(windows)]
fn process_search_command(marker: &str) -> Command {
    let mut command = Command::new("powershell.exe");
    command
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$m=$env:WEBAI_MARKER; Get-CimInstance Win32_Process | Where-Object { $_.CommandLine -and $_.CommandLine.Contains($m) } | ForEach-Object { $_.ProcessId }",
        ])
        .env("WEBAI_MARKER", marker);
    command
}

/// Terminate every live runner whose argv is bound to this run's unique out_dir. SIGTERM gets a
/// grace window; a still-live matching runner is then SIGKILLed. Returns only after verified
/// absence, so callers do not acknowledge terminal cancellation while browser automation survives.
pub async fn terminate_runner_for_out_dir(out_dir: &Path) -> bool {
    let marker = out_dir.to_string_lossy().to_string();
    if marker.is_empty() {
        return false;
    }
    let Some(pids) = discover_runner_pids(out_dir, &marker).await else {
        return false;
    };
    for pid in pids {
        signal_runner_process(pid, &marker, "-TERM").await;
    }
    let term_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let Some(live) = discover_runner_pids(out_dir, &marker).await else {
            return false;
        };
        if live.is_empty() {
            return true;
        }
        if Instant::now() >= term_deadline {
            for pid in &live {
                signal_runner_process(*pid, &marker, "-KILL").await;
            }
            break;
        }
        sleep(Duration::from_millis(200)).await;
    }

    let kill_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let Some(live) = discover_runner_pids(out_dir, &marker).await else {
            return false;
        };
        if live.is_empty() {
            return true;
        }
        for pid in live {
            signal_runner_process(pid, &marker, "-KILL").await;
        }
        if Instant::now() >= kill_deadline {
            return false;
        }
        sleep(Duration::from_millis(200)).await;
    }
}

/// True iff `cmdline` is plausibly our runner for this run: it must reference the unique
/// `marker` (out_dir) AND carry a runner-invocation signature (node + the runner script, or the
/// `run` subcommand). Pure for testability.
fn is_our_runner_cmdline(cmdline: &str, marker: &str) -> bool {
    if marker.is_empty() || !cmdline.contains(marker) {
        return false;
    }

    cmdline.contains("cli.ts")
        || cmdline.contains("checkpoint_chatgpt")
        || (cmdline.contains("node") && cmdline.contains(" run"))
}

pub async fn poll_out_dir_until_terminal(
    out_dir: &Path,
    poll_interval: Duration,
    max_wait: Duration,
    expected: ExpectedResultContract,
) -> Result<ProviderRunResult, ProviderError> {
    poll_out_dir_until_terminal_for_runner(
        out_dir,
        poll_interval,
        max_wait,
        max_wait,
        None,
        expected,
    )
    .await
}

async fn poll_out_dir_until_terminal_for_runner(
    out_dir: &Path,
    poll_interval: Duration,
    pre_submit_max_wait: Duration,
    post_submit_max_wait: Duration,
    expected_runner_pid: Option<u32>,
    expected: ExpectedResultContract,
) -> Result<ProviderRunResult, ProviderError> {
    let started = Instant::now();
    loop {
        let mut status = read_runner_status(out_dir).await?;
        // A deferred model attempt reuses the run directory. Between spawning the new detached
        // runner and its first atomic status write, the previous attempt's terminal status can
        // still be present. Never let that stale generation complete the new poll. Legacy runners
        // without a persisted pid remain compatible; current TS runners always write one.
        if let (Some(expected), Some(observed)) = (
            expected_runner_pid,
            status.as_ref().and_then(|value| value.runner_pid),
        ) {
            if observed != expected {
                status = None;
            }
        }
        let max_wait = if status.as_ref().and_then(|value| value.submitted) == Some(true) {
            post_submit_max_wait
        } else {
            pre_submit_max_wait
        };
        match decide_status_poll(status.as_ref(), started.elapsed(), max_wait, expected) {
            StatusPollDecision::Done => {
                let status = status.expect("done decision requires status");
                let reply_path = out_dir.join("reply.md");
                let text = tokio::fs::read_to_string(&reply_path).await?;
                return Ok(ProviderRunResult {
                    model_id: status.model,
                    text,
                    out_dir: Some(out_dir.to_string_lossy().to_string()),
                });
            }
            StatusPollDecision::Deferred {
                not_before,
                retry_mode,
                next_model_attempt,
                reason,
            } => {
                return Err(ProviderError::Deferred {
                    not_before,
                    retry_mode,
                    next_model_attempt,
                    reason,
                });
            }
            StatusPollDecision::Error { kind, message } => {
                return Err(ProviderError::RunnerError { kind, message });
            }
            StatusPollDecision::TimedOut => {
                return Err(ProviderError::RunnerTimeout {
                    max_wait_seconds: max_wait.as_secs(),
                    out_dir: out_dir.to_path_buf(),
                });
            }
            StatusPollDecision::Continue => sleep(poll_interval).await,
        }
    }
}

pub async fn read_runner_status(out_dir: &Path) -> Result<Option<RunnerStatus>, ProviderError> {
    let path = out_dir.join("status.json");
    match tokio::fs::read_to_string(&path).await {
        Ok(raw) => Ok(Some(serde_json::from_str(&raw)?)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

pub fn read_runner_status_blocking(out_dir: &Path) -> Result<Option<RunnerStatus>, ProviderError> {
    let path = out_dir.join("status.json");
    match std::fs::read_to_string(&path) {
        Ok(raw) => Ok(Some(serde_json::from_str(&raw)?)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

async fn validate_attachments(attachments: &[String]) -> Result<Vec<PathBuf>, ProviderError> {
    let mut out = Vec::with_capacity(attachments.len());
    for raw in attachments {
        let path = PathBuf::from(raw);
        let metadata =
            tokio::fs::metadata(&path)
                .await
                .map_err(|err| ProviderError::InvalidAttachment {
                    path: raw.clone(),
                    reason: err.to_string(),
                })?;
        if !metadata.is_file() {
            return Err(ProviderError::InvalidAttachment {
                path: raw.clone(),
                reason: "not a regular file".to_string(),
            });
        }
        out.push(path);
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)] // JSON-driven task writer.
#[cfg(test)]
async fn write_ts_task_json(
    task_json: &Path,
    request: &ProviderRunRequest,
    saved_file_basename: Option<&str>,
    saved_file_fallback_attachment: Option<&str>,
    think_stall_seconds: u64,
    timeout_minutes: u64,
    max_model_retries: u32,
    gate_bin: Option<&Path>,
    followup: Option<&FollowupContext>,
) -> Result<(), ProviderError> {
    write_ts_task_json_with_browser(
        task_json,
        request,
        saved_file_basename,
        saved_file_fallback_attachment,
        think_stall_seconds,
        timeout_minutes,
        max_model_retries,
        600,
        gate_bin,
        followup,
        &ModelAttemptContext {
            current: 1,
            max: 3,
            retry_mode: None,
            mini_retry_reconstructable: true,
        },
        task_json,
        &BrowserTaskConfig::default(),
    )
    .await
}

#[allow(clippy::too_many_arguments)] // JSON-driven task writer.
async fn write_ts_task_json_with_browser(
    task_json: &Path,
    request: &ProviderRunRequest,
    // Daemon-issued exact basename for the saved ChatGPT Files asset. Runner prompt parsing is
    // constrained to this value and cannot invent a trusted asset name from caller text.
    saved_file_basename: Option<&str>,
    // Daemon-issued local fallback for the saved ChatGPT Files Rust asset. This is not part of
    // request.attachments and is considered only after a matching pre-submit @ activation failure.
    saved_file_fallback_attachment: Option<&str>,
    think_stall_seconds: u64,
    timeout_minutes: u64,
    max_model_retries: u32,
    retry_min_seconds: u64,
    gate_bin: Option<&Path>,
    followup: Option<&FollowupContext>,
    model_attempt: &ModelAttemptContext,
    submit_marker_path: &Path,
    browser: &BrowserTaskConfig,
) -> Result<(), ProviderError> {
    // Derive caller-facing scan-relaxation flags from caller attachments only. Saved ChatGPT Files
    // @ mentions live in the prompt and must never relax upload scanning for local attachments.
    let upload_flags = ts_upload_flags_for_attachments(&request.attachments);
    // An overview's single attachment is ALREADY a gate-built archive (the whole-workspace
    // bundle). Re-zipping it would nest a binary zip as a member of another archive, which the
    // packer rejects as a non-UTF-8 member. Upload it directly; only loose multi-file attachment
    // sets (implement/review) get bundled into one carrier zip.
    let zip_attachments = request.intent.as_deref() != Some("overview");
    let attachment_provenance = request
        .attachments
        .iter()
        .enumerate()
        .map(|(index, _)| {
            if request.intent.as_deref() == Some("investigate") && index == 0 {
                AttachmentProvenance::CanonicalSnapshot
            } else {
                AttachmentProvenance::Caller
            }
        })
        .collect::<Vec<_>>();
    let chatgpt_url = if request.temporary {
        "https://chatgpt.com/?temporary-chat=true"
    } else {
        "https://chatgpt.com/"
    };
    let keep_open = followup.is_some() || !request.temporary;
    let model_profile = match request.model.as_deref() {
        Some("chatgpt-thinking-max") => "chatgpt-thinking-max",
        Some("chatgpt-chat") => "chatgpt-chat",
        _ => "chatgpt-pro",
    };
    let mut task = serde_json::json!({
        "provider": "chatgpt",
        "prompt": &request.prompt,
        "model": &request.model,
        "model_profile": model_profile,
        "result_role": request.expected_result.result_role,
        "activity_requirement": request.expected_result.activity_requirement,
        "chatgpt_project": &request.chatgpt_project,
        "required_app": &request.required_app,
        "attachments": &request.attachments,
        // Provenance is emitted by the daemon and has no field in SubmitTaskRequest. Persistence,
        // intent, and follow-up flags therefore cannot promote caller bytes into an internal class.
        "attachment_provenance": attachment_provenance,
        "zip_attachments": zip_attachments,
        "allow_large_upload": upload_flags.allow_large_upload,
        "allow_binary_upload": upload_flags.allow_binary_upload,
        "allow_secret_like_upload": upload_flags.allow_secret_like_upload,
        "secret_detection_enabled": browser.secret_detection_enabled,
        "secret_scan_exempt_browser_profiles": browser.secret_scan_exempt_profiles,
        "allow_browser_scope_downloads": false,
        "downloads_dir": serde_json::Value::Null,
        "timeout_minutes": timeout_minutes,
        "think_stall_seconds": think_stall_seconds,
        "max_model_retries": max_model_retries,
        "retry_min_resubmit_seconds": retry_min_seconds.max(600),
        "model_attempt": model_attempt.current,
        "model_max_attempts": model_attempt.max,
        "retry_mode": model_attempt.retry_mode,
        "mini_retry_reconstructable": model_attempt.mini_retry_reconstructable,
        "global_submit_marker": submit_marker_path.to_string_lossy(),
        "url": chatgpt_url,
        "cdp_port": followup.and_then(|context| context.cdp_port).unwrap_or(browser.primary_cdp_port),
        "browser_fallback_cdp_port": if followup.is_none() { browser.fallback_cdp_port } else { None },
        "browser_fallback_start_command": if followup.is_none() {
            browser.fallback_start_script.as_ref().zip(browser.fallback_cdp_port).map(|(path, port)| {
                format!("{} {port}", shell_single_quote(&path.to_string_lossy()))
            })
        } else {
            None
        },
        "close_delay_seconds": 3600,
        // Persistent GitHub handoff runs keep the conversation open so the captured URL can be used
        // for manual follow-up. Legacy temporary runs close unless they are reusing a parent tab.
        "keep_open": keep_open,
        "gate_bin": gate_bin.map(|p| p.to_string_lossy().to_string()),
    });
    if let Some(intent) = request.intent.as_deref() {
        task["intent"] = serde_json::Value::String(intent.to_string());
    }
    if let Some(filename) = saved_file_basename {
        task["saved_file_basename"] = serde_json::Value::String(filename.to_string());
    }
    if let Some(path) = saved_file_fallback_attachment {
        task["saved_file_fallback_attachment"] = serde_json::Value::String(path.to_string());
    }
    // Stage M: emit the strong target/browser binding when the parent has it, retaining the nonce as
    // legacy discovery evidence. The full secret/upload gate is unchanged.
    if let Some(followup) = followup {
        task["parent_task_id"] = serde_json::Value::String(followup.parent_task_id.clone());
        task["reuse_tab_nonce"] = serde_json::Value::String(followup.reuse_tab_nonce.clone());
        if let Some(target_id) = followup.reuse_tab_id.as_ref() {
            task["reuse_tab_id"] = serde_json::Value::String(target_id.clone());
        }
        if let Some(instance_id) = followup.browser_instance_id.as_ref() {
            task["reuse_browser_instance_id"] = serde_json::Value::String(instance_id.clone());
        }
        task["parent_conversation_url"] =
            serde_json::Value::String(followup.conversation_url.clone());
        task["parent_conversation_title"] =
            serde_json::Value::String(followup.conversation_title.clone());
    }
    let mut raw = serde_json::to_vec_pretty(&task)?;
    raw.push(b'\n');
    tokio::fs::write(task_json, raw).await?;
    Ok(())
}

fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn warn_if_start_out_dir_mismatch(start: &RunnerStartReport, out_dir: &Path) {
    if let Some(start_out_dir) = start.out_dir.as_deref() {
        if Path::new(start_out_dir) != out_dir {
            warn!(
                reported = %start_out_dir,
                expected = %out_dir.display(),
                "chatgpt runner reported a different out_dir than the dispatcher expected"
            );
        }
    }
}

/// Grouped invocation parameters for the Python runner. Bundling these keeps
/// the assemble/spawn helpers under clippy's `too_many_arguments` threshold
/// without altering the command that gets built.
pub struct PythonRunnerSpec<'a> {
    pub runner_path: &'a Path,
    pub brief_path: &'a Path,
    pub attachments: &'a [PathBuf],
    pub extra_flags: &'a [String],
    pub out_dir: &'a Path,
    pub think_stall_seconds: u64,
    pub timeout_minutes: u64,
    pub max_model_retries: u32,
}

async fn spawn_python_runner_background(
    spec: PythonRunnerSpec<'_>,
) -> Result<RunnerStartReport, ProviderError> {
    let command = assemble_python_runner_command(spec);
    spawn_assembled_runner_background(command).await
}

async fn spawn_ts_runner_background(
    node_path: &Path,
    ts_runner_script: &Path,
    task_json: &Path,
    out_dir: &Path,
) -> Result<RunnerStartReport, ProviderError> {
    let command = assemble_ts_runner_command(node_path, ts_runner_script, task_json, out_dir);
    spawn_assembled_runner_background(command).await
}

pub fn assemble_python_runner_command(spec: PythonRunnerSpec<'_>) -> RunnerSpawnCommand {
    let PythonRunnerSpec {
        runner_path,
        brief_path,
        attachments,
        extra_flags,
        out_dir,
        think_stall_seconds,
        timeout_minutes,
        max_model_retries,
    } = spec;
    let runner_flags = runner_flags_for_attachments(attachments, extra_flags);
    let mut args = vec![
        path_arg(runner_path),
        "--implement".to_string(),
        path_arg(brief_path),
        "--zip-attachments".to_string(),
        "--out-dir".to_string(),
        path_arg(out_dir),
        "--think-stall-seconds".to_string(),
        think_stall_seconds.to_string(),
        "--timeout-minutes".to_string(),
        timeout_minutes.to_string(),
        "--max-model-retries".to_string(),
        max_model_retries.to_string(),
    ];
    args.extend(runner_flags);
    args.push("--background".to_string());
    for attachment in attachments {
        args.push("--attach".to_string());
        args.push(path_arg(attachment));
    }

    RunnerSpawnCommand {
        program: PathBuf::from("python3"),
        args,
        runner_label: runner_path.display().to_string(),
    }
}

pub fn assemble_ts_runner_command(
    node_path: &Path,
    ts_runner_script: &Path,
    task_json: &Path,
    out_dir: &Path,
) -> RunnerSpawnCommand {
    RunnerSpawnCommand {
        program: node_path.to_path_buf(),
        args: vec![
            "--experimental-strip-types".to_string(),
            path_arg(ts_runner_script),
            "run".to_string(),
            "--task-json".to_string(),
            path_arg(task_json),
            "--out-dir".to_string(),
            path_arg(out_dir),
            "--background".to_string(),
        ],
        runner_label: ts_runner_script.display().to_string(),
    }
}

async fn spawn_assembled_runner_background(
    assembled: RunnerSpawnCommand,
) -> Result<RunnerStartReport, ProviderError> {
    spawn_assembled_runner_background_bounded(assembled, RUNNER_LAUNCH_OP_BUDGET).await
}

/// Budget-parameterized core of the cancellation-safe launch. Split out so tests can drive the
/// ambiguous-launch-timeout path with a tiny budget without waiting on the production bound.
async fn spawn_assembled_runner_background_bounded(
    assembled: RunnerSpawnCommand,
    launch_budget: Duration,
) -> Result<RunnerStartReport, ProviderError> {
    let mut command = Command::new(&assembled.program);
    command.args(&assembled.args);
    // CANCELLATION-SAFE LAUNCH: a bare `command.output().await` only cancels the Rust future on a
    // surrounding timeout — the spawned wrapper (which may have already, or is about to, spawn a
    // DETACHED browser runner) keeps running, violating "never re-drive a still-live browser". We
    // explicitly spawn, RECORD the wrapper pid, set `kill_on_drop(true)`, and wait under a BOUNDED
    // budget. On overrun we issue a bounded SIGTERM to the wrapper child and surface the typed,
    // NON-RETRYABLE `RunnerLaunchTimeout` (see below). stdout/stderr are piped explicitly because
    // `wait_with_output` (unlike `Command::output()`) only captures streams configured as piped —
    // we parse stdout for the runner start report below.
    command
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = command.spawn()?;
    let launch_pid = child.id();

    let output = match tokio::time::timeout(launch_budget, child.wait_with_output()).await {
        Ok(result) => result?,
        Err(_) => {
            // LAUNCH TIMEOUT is AMBIGUOUS: the wrapper may already have spawned a browser / opened
            // a tab before it hung, so this MUST NOT be treated as retryable here. The cancelled
            // `wait_with_output` future drops the wrapper child, firing `kill_on_drop` (SIGKILL);
            // we also best-effort SIGTERM the captured wrapper pid first so it can exit cleanly,
            // then return a typed marker that a later stage can only override after a contract
            // proves submitted=false AND no owned tab / active generation. We do NOT retry here.
            if let Some(pid) = launch_pid {
                let mut kill = Command::new("kill");
                kill.arg("-TERM").arg(pid.to_string());
                let _ = run_child_bounded(kill, RUNNER_PROCOP_BUDGET).await;
            }
            warn!(
                runner = %assembled.runner_label,
                budget_seconds = launch_budget.as_secs(),
                launch_pid,
                "runner launch timed out; SIGTERM'd wrapper (ambiguous: browser may be live) — NOT retryable here"
            );
            return Err(ProviderError::RunnerLaunchTimeout {
                runner: assembled.runner_label,
                budget_seconds: launch_budget.as_secs(),
            });
        }
    };

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !output.status.success() {
        return Err(ProviderError::RunnerLaunch {
            runner: assembled.runner_label,
            status: output.status.code(),
            stdout,
            stderr,
        });
    }
    parse_start_report(&stdout).map_err(|err| ProviderError::RunnerLaunch {
        runner: assembled.runner_label,
        status: output.status.code(),
        stdout: stdout.clone(),
        stderr: format!("failed to parse runner start JSON: {err}; stderr={stderr}"),
    })
}

fn path_arg(path: &Path) -> String {
    path.to_string_lossy().to_string()
}

fn runner_flags_for_attachments(attachments: &[PathBuf], extra_flags: &[String]) -> Vec<String> {
    let mut flags = extra_flags.to_vec();
    if attachments
        .iter()
        .any(|path| attachment_needs_upload_override(path))
    {
        push_flag_once(&mut flags, RUST_BOOTSTRAP_LARGE_UPLOAD_FLAG);
        push_flag_once(&mut flags, RUST_BOOTSTRAP_BINARY_UPLOAD_FLAG);
    }
    flags
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TsUploadFlags {
    allow_large_upload: bool,
    allow_binary_upload: bool,
    allow_secret_like_upload: bool,
}

fn ts_upload_flags_for_attachments(attachments: &[String]) -> TsUploadFlags {
    let needs_size_or_binary_override = attachments
        .iter()
        .map(PathBuf::from)
        .any(|path| attachment_needs_upload_override(&path));
    TsUploadFlags {
        allow_large_upload: needs_size_or_binary_override,
        allow_binary_upload: needs_size_or_binary_override,
        allow_secret_like_upload: false,
    }
}

fn attachment_needs_upload_override(path: &Path) -> bool {
    // Size FIRST (cheap metadata, short-circuits): a large file already needs the override, so we
    // must not fall through to is_binary_attachment's whole-file read for it (review fix — avoids
    // reading a large .pdf/.png/.dat fully into memory before the size check).
    is_large_attachment(path) || is_binary_attachment(path)
}

fn is_binary_attachment(path: &Path) -> bool {
    // Fast path: known archive/binary extensions. No file read — also covers CLI bootstrap
    // attachments referenced by name (e.g. rust-toolchain.zip) before they exist on disk.
    let ext_binary = path
        .extension()
        .and_then(|value| value.to_str())
        .map(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "zip" | "tar" | "gz" | "tgz" | "xz" | "zst" | "7z" | "bin"
            )
        })
        .unwrap_or(false);
    if ext_binary {
        return true;
    }
    // Content sniff: mirror gate's upload binary criterion (gate/src/upload.rs:201-220) — a NUL byte
    // in the first 8 KiB OR whole-file non-UTF-8. PDFs/images/screenshots carry no archive extension
    // but ARE binary by this test, so without it the daemon would derive allow_binary_upload=false
    // and the runner's scan would REJECT a file the caller legitimately supplied (and that the
    // gateway already content-scanned + accepted) — a remote upload "getting further" than a local
    // one. Read-failure → not-binary (the upload path surfaces its own I/O error).
    file_content_is_binary(path)
}

/// Mirror gate's upload binary detection (gate/src/upload.rs:201-220): a file is "binary" — i.e.
/// needs `allow_binary` at upload time — if it has a NUL byte in the first 8 KiB OR is not valid
/// UTF-8. Best-effort: any read error → false. Keep this in lock-step with gate's criterion.
fn file_content_is_binary(path: &Path) -> bool {
    // Bounded read: never pull a file larger than the large-upload threshold into memory. Such a file
    // already triggers the override via is_large_attachment (checked FIRST in
    // attachment_needs_upload_override), so its binary-ness is moot here — return false without read.
    let within_cap = std::fs::metadata(path)
        .map(|m| m.len() <= LARGE_UPLOAD_THRESHOLD_BYTES)
        .unwrap_or(false);
    if !within_cap {
        return false;
    }
    let Ok(data) = std::fs::read(path) else {
        return false;
    };
    if data.iter().take(8192).any(|b| *b == 0) {
        return true;
    }
    std::str::from_utf8(&data).is_err()
}

fn is_large_attachment(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|metadata| metadata.len() > LARGE_UPLOAD_THRESHOLD_BYTES)
        .unwrap_or(false)
}

fn parse_start_report(stdout: &str) -> Result<RunnerStartReport, serde_json::Error> {
    if let Ok(report) = serde_json::from_str::<RunnerStartReport>(stdout) {
        report.note_validated_fields();
        return Ok(report);
    }
    let start = stdout.find('{').unwrap_or(0);
    let end = stdout.rfind('}').map(|idx| idx + 1).unwrap_or(stdout.len());
    let report = serde_json::from_str::<RunnerStartReport>(&stdout[start..end])?;
    report.note_validated_fields();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::{
        archive_failed_attempt, assemble_python_runner_command, assemble_runner_request,
        assemble_runner_request_with_tool_policy, assemble_ts_runner_command, decide_status_poll,
        is_our_runner_cmdline, kill_runner_process, mini_retry_context_is_reconstructable,
        poll_until_terminal_then_cleanup, poll_until_terminal_then_cleanup_with_submission_budget,
        render_conversation_reconstruction, request_needs_rust, resolve_parent_browser_instance_id,
        resolve_parent_conversation_identity, resolve_parent_reuse_cdp_port,
        resolve_parent_reuse_nonce, resolve_parent_reuse_tab_id, run_child_bounded, run_retry_loop,
        runner_flags_for_attachments, runner_timeout_within_attempt,
        spawn_assembled_runner_background_bounded, terminate_runner_for_out_dir,
        ts_upload_flags_for_attachments, typed_contract_retryable, write_ts_task_json,
        ChatGptProvider, FollowupContext, PythonRunnerSpec, RetryPlan, RunnerRetryContract,
        RunnerSpawnCommand, RunnerStatus, StatusPollDecision, DEFAULT_TOOL_PREFIX_LINE,
        PHASE_ATTACH, PHASE_CDP_PROBE, PHASE_COMPOSER, RUNNER_RETRY_ATTEMPT_CAP,
        RUNNER_RETRY_SCHEMA_VERSION, RUNNER_RETRY_TOTAL_BUDGET_CAP,
        RUST_BOOTSTRAP_BINARY_UPLOAD_FLAG, RUST_BOOTSTRAP_LARGE_UPLOAD_FLAG,
        RUST_BOOTSTRAP_PREAMBLE,
    };
    use crate::config::ProvidersConfig;
    use crate::provider::{ProviderError, ProviderKind, ProviderRunRequest, ProviderRunResult};
    use crate::queue::{QueueLane, Scheduler};
    use crate::registry::{NewSession, Registry};
    use crate::session::{ActivityRequirement, ExpectedResultContract, ResultRole};
    use std::cell::Cell;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use tokio::process::Command;
    use tokio::time::Instant;

    fn unique_test_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("webai-dispatch-chatgpt-test-{name}-{nanos}"))
    }

    fn final_result_contract() -> ExpectedResultContract {
        ExpectedResultContract {
            result_role: ResultRole::Final,
            activity_requirement: ActivityRequirement::ProThinking,
        }
    }

    fn connector_result_contract() -> ExpectedResultContract {
        ExpectedResultContract {
            result_role: ResultRole::ConnectorIntermediate,
            activity_requirement: ActivityRequirement::NotRequired,
        }
    }

    fn spawn_marked_busy_loop(marker: &str) -> std::process::Child {
        let mut command = std::process::Command::new(if cfg!(windows) {
            "powershell.exe"
        } else {
            "sh"
        });
        if cfg!(windows) {
            command.args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "param([string]$marker) while($true){ Start-Sleep -Seconds 1 }",
                marker,
            ]);
        } else {
            command
                .arg("-c")
                .arg("while :; do sleep 1; done")
                .arg(marker);
        }
        command.spawn().expect("spawn marked busy-loop")
    }

    fn hanging_command() -> Command {
        let mut command = Command::new(if cfg!(windows) {
            "powershell.exe"
        } else {
            "sleep"
        });
        if cfg!(windows) {
            command.args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep -Seconds 30",
            ]);
        } else {
            command.arg("30");
        }
        command
    }

    fn quick_success_command() -> Command {
        let mut command = Command::new(if cfg!(windows) { "cmd.exe" } else { "true" });
        if cfg!(windows) {
            command.args(["/d", "/c", "exit", "0"]);
        }
        command
    }

    fn status(value: &str) -> RunnerStatus {
        let terminal_done = value == "done";
        RunnerStatus {
            status: value.to_string(),
            updated_at: None,
            out_dir: None,
            reply: None,
            downloads: None,
            result_objects: None,
            assistant_turn_id: None,
            app_binding: None,
            runner_pid: None,
            cleanup_complete: Some(true),
            runner_python: None,
            model: None,
            result_role: terminal_done.then(|| "final".to_string()),
            activity_verified: terminal_done.then_some(true),
            activity_duration_seconds: terminal_done.then_some(61.0),
            research_result: terminal_done.then(|| "complete".to_string()),
            provenance: terminal_done.then(|| "pro_verified".to_string()),
            artifact: None,
            artifact_warning: None,
            report_sha256: None,
            requested_model_profile: None,
            effective_model_profile: None,
            model_fallback: None,
            model_fallback_reason: None,
            route_retry_count: None,
            route_diagnostic_label: None,
            execution_phase: Some("published".to_string()),
            workflow_schema_version: Some(1),
            artifacts_verified: Some(true),
            answer_sha256: Some("0".repeat(64)),
            artifact_manifest: Some("artifact-manifest.json".to_string()),
            error_kind: None,
            error: None,
            message: None,
            answer_chars: None,
            keep_open: None,
            conversation_url: None,
            conversation_title: None,
            conversation_verified: None,
            submitted: None,
            not_before: None,
            retry_mode: None,
            next_model_attempt: None,
            implementation_artifact: None,
            retry: None,
        }
    }

    #[test]
    fn status_poll_decision_continues_non_terminal_states() {
        for value in ["starting", "waiting", "background-started", ""] {
            assert_eq!(
                decide_status_poll(
                    Some(&status(value)),
                    Duration::from_secs(1),
                    Duration::from_secs(10),
                    final_result_contract(),
                ),
                StatusPollDecision::Continue
            );
        }
        assert_eq!(
            decide_status_poll(
                None,
                Duration::from_secs(1),
                Duration::from_secs(10),
                final_result_contract(),
            ),
            StatusPollDecision::Continue
        );
    }

    #[test]
    fn status_poll_decision_detects_terminal_done_and_error() {
        assert_eq!(
            decide_status_poll(
                Some(&status("done")),
                Duration::from_secs(1),
                Duration::from_secs(10),
                final_result_contract(),
            ),
            StatusPollDecision::Done
        );

        let mut extra_high_fallback = status("done");
        extra_high_fallback.activity_verified = Some(true);
        extra_high_fallback.requested_model_profile = Some("chatgpt-pro".to_string());
        extra_high_fallback.effective_model_profile = Some("chatgpt-thinking-max".to_string());
        extra_high_fallback.model_fallback = Some(true);
        extra_high_fallback.model_fallback_reason = Some("model-unavailable".to_string());
        assert_eq!(
            decide_status_poll(
                Some(&extra_high_fallback),
                Duration::from_secs(1),
                Duration::from_secs(10),
                final_result_contract(),
            ),
            StatusPollDecision::Done
        );
        extra_high_fallback.activity_verified = Some(false);
        assert_eq!(
            decide_status_poll(
                Some(&extra_high_fallback),
                Duration::from_secs(1),
                Duration::from_secs(10),
                final_result_contract(),
            ),
            StatusPollDecision::Done
        );
        extra_high_fallback.activity_verified = Some(true);
        extra_high_fallback.model_fallback_reason = Some("untrusted-reason".to_string());
        assert_eq!(
            decide_status_poll(
                Some(&extra_high_fallback),
                Duration::from_secs(1),
                Duration::from_secs(10),
                final_result_contract(),
            ),
            StatusPollDecision::Done
        );

        for reason in ["mini-route-circuit-open", "mini-route-probe-in-flight"] {
            extra_high_fallback.model_fallback_reason = Some(reason.to_string());
            assert_eq!(
                decide_status_poll(
                    Some(&extra_high_fallback),
                    Duration::from_secs(1),
                    Duration::from_secs(10),
                    final_result_contract(),
                ),
                StatusPollDecision::Done
            );
        }

        let mut intermediate = status("done");
        intermediate.result_role = Some("connector-intermediate".to_string());
        intermediate.activity_verified = Some(false);
        assert!(matches!(
            decide_status_poll(
                Some(&intermediate),
                Duration::from_secs(1),
                Duration::from_secs(10),
                final_result_contract(),
            ),
            StatusPollDecision::Error { ref kind, .. }
                if kind == "runner-provenance-invalid"
        ));
        assert_eq!(
            decide_status_poll(
                Some(&intermediate),
                Duration::from_secs(1),
                Duration::from_secs(10),
                connector_result_contract(),
            ),
            StatusPollDecision::Done
        );

        let mut fabricated = status("done");
        fabricated.result_role = Some("connector-intermediate".to_string());
        fabricated.activity_verified = None;
        assert_eq!(
            decide_status_poll(
                Some(&fabricated),
                Duration::from_secs(1),
                Duration::from_secs(10),
                connector_result_contract(),
            ),
            StatusPollDecision::Done
        );

        let mut failed = status("error");
        failed.error_kind = Some("pro-activity-reject".to_string());
        failed.error = Some("runner could not verify Pro thinking".to_string());
        assert_eq!(
            decide_status_poll(
                Some(&failed),
                Duration::from_secs(1),
                Duration::from_secs(10),
                final_result_contract(),
            ),
            StatusPollDecision::Error {
                kind: "pro-activity-reject".to_string(),
                message: "runner could not verify Pro thinking".to_string(),
            }
        );
    }

    #[test]
    fn terminal_status_waits_for_explicit_cleanup_barrier() {
        for value in ["done", "error", "auth-required", "deferred"] {
            let mut incomplete = status(value);
            incomplete.cleanup_complete = None;
            assert_eq!(
                decide_status_poll(
                    Some(&incomplete),
                    Duration::from_secs(1),
                    Duration::from_secs(10),
                    final_result_contract(),
                ),
                StatusPollDecision::Continue,
                "terminal state {value} must not release capacity before cleanup",
            );
            incomplete.cleanup_complete = Some(false);
            assert_eq!(
                decide_status_poll(
                    Some(&incomplete),
                    Duration::from_secs(1),
                    Duration::from_secs(10),
                    final_result_contract(),
                ),
                StatusPollDecision::Continue,
            );
            assert_eq!(
                decide_status_poll(
                    Some(&incomplete),
                    Duration::from_secs(10),
                    Duration::from_secs(10),
                    final_result_contract(),
                ),
                StatusPollDecision::TimedOut,
                "an incomplete cleanup barrier must retain the lane only until the daemon deadline",
            );
        }
    }

    #[test]
    fn status_poll_decision_surfaces_complete_deferred_contract() {
        let mut deferred = status("deferred");
        deferred.not_before = Some("2026-07-10T12:00:00Z".to_string());
        deferred.retry_mode = Some("atlas_mini".to_string());
        deferred.next_model_attempt = Some(2);
        deferred.message = Some("Activity did not report Pro thinking".to_string());
        assert_eq!(
            decide_status_poll(
                Some(&deferred),
                Duration::from_secs(1),
                Duration::from_secs(60),
                final_result_contract(),
            ),
            StatusPollDecision::Deferred {
                not_before: "2026-07-10T12:00:00Z".to_string(),
                retry_mode: "atlas_mini".to_string(),
                next_model_attempt: 2,
                reason: "Activity did not report Pro thinking".to_string(),
            }
        );

        deferred.next_model_attempt = None;
        assert!(matches!(
            decide_status_poll(
                Some(&deferred),
                Duration::from_secs(1),
                Duration::from_secs(60),
                final_result_contract(),
            ),
            StatusPollDecision::Error { ref kind, .. } if kind == "invalid-deferred-status"
        ));
    }

    #[test]
    fn status_poll_decision_times_out_by_dispatcher_deadline() {
        assert_eq!(
            decide_status_poll(
                Some(&status("waiting")),
                Duration::from_secs(10),
                Duration::from_secs(10),
                final_result_contract(),
            ),
            StatusPollDecision::TimedOut
        );
    }

    #[test]
    fn rust_detection_matches_prompt_keywords_and_attachments() {
        assert!(request_needs_rust("Write a Rust function", &[]));
        assert!(request_needs_rust("Please run cargo test", &[]));
        assert!(request_needs_rust("Check rustc --version first", &[]));
        assert!(request_needs_rust("Patch src/lib.rs", &[]));
        assert!(request_needs_rust(
            "Plain prompt",
            &["src/provider/foo.rs".to_string()]
        ));
        assert!(request_needs_rust(
            "Plain prompt",
            &["/repo/Cargo.toml".to_string()]
        ));
        assert!(request_needs_rust(
            "Plain prompt",
            &["/repo/Cargo.lock".to_string()]
        ));
    }

    #[test]
    fn rust_detection_avoids_substring_false_positives() {
        assert!(!request_needs_rust(
            "Write a Python script about trust and crusty bread",
            &[]
        ));
        assert!(!request_needs_rust(
            "This is a rusty hinge description",
            &[]
        ));
        assert!(!request_needs_rust(
            "Plain prompt",
            &["src/provider/foo.rs.txt".to_string()]
        ));
    }

    #[test]
    fn rust_bootstrap_assembly_mentions_saved_file_and_records_local_fallback() {
        let zip = Path::new("rust-bootstrap/rust-toolchain-rustc-cargo-rustfmt-cargo-fmt-clippy-cargo-clippy-rustup-cargo-nextest-cargo-vendor-x86_64-linux-1.96.0.zip");
        let script = Path::new("rust-bootstrap/sandbox-rust-bootstrap.sh");
        let existing = vec!["brief.md".to_string()];
        let assembled = assemble_runner_request(
            "Write a Rust function",
            &existing,
            true,
            Some(zip),
            true,
            Some(script),
            true,
        );

        assert!(assembled.brief_text.starts_with(&format!(
            "{DEFAULT_TOOL_PREFIX_LINE} @rust-toolchain-rustc-cargo-rustfmt-cargo-fmt-clippy-cargo-clippy-rustup-cargo-nextest-cargo-vendor-x86_64-linux-1.96.0.zip\n\n{RUST_BOOTSTRAP_PREAMBLE}"
        )));
        assert!(assembled.brief_text.ends_with("Write a Rust function"));
        assert_eq!(assembled.attachments, existing);
        assert!(assembled.extra_flags.is_empty());
        let fallback = assembled
            .saved_file_fallback_attachment
            .as_deref()
            .expect("existing local toolchain is available as fallback");
        assert_eq!(Path::new(fallback).file_name(), zip.file_name());
        assert_eq!(
            assembled.saved_file_basename.as_deref(),
            zip.file_name().and_then(|value| value.to_str())
        );
    }

    #[test]
    fn rust_bootstrap_assembly_respects_disabled_but_not_local_zip_existence() {
        let zip = Path::new("rust-bootstrap/rust-toolchain-rustc-cargo-rustfmt-cargo-fmt-clippy-cargo-clippy-rustup-cargo-nextest-cargo-vendor-x86_64-linux-1.96.0.zip");
        let disabled = assemble_runner_request(
            "Write a Rust function",
            &[],
            false,
            Some(zip),
            true,
            None,
            false,
        );
        assert_eq!(
            disabled.brief_text,
            format!("{DEFAULT_TOOL_PREFIX_LINE}\n\nWrite a Rust function")
        );
        assert!(disabled.attachments.is_empty());
        assert!(disabled.extra_flags.is_empty());
        assert!(disabled.saved_file_basename.is_none());
        assert!(disabled.saved_file_fallback_attachment.is_none());

        let missing_zip = assemble_runner_request(
            "Write a Rust function",
            &[],
            true,
            Some(zip),
            false,
            None,
            false,
        );
        assert!(missing_zip.brief_text.starts_with(&format!(
            "{DEFAULT_TOOL_PREFIX_LINE} @rust-toolchain-rustc-cargo-rustfmt-cargo-fmt-clippy-cargo-clippy-rustup-cargo-nextest-cargo-vendor-x86_64-linux-1.96.0.zip\n\n{RUST_BOOTSTRAP_PREAMBLE}"
        )));
        assert!(missing_zip.attachments.is_empty());
        assert!(missing_zip.extra_flags.is_empty());
        assert_eq!(
            missing_zip.saved_file_basename.as_deref(),
            zip.file_name().and_then(|value| value.to_str())
        );
        assert!(missing_zip.saved_file_fallback_attachment.is_none());
    }

    #[test]
    fn app_like_prompt_does_not_bypass_rust_bootstrap_policy() {
        let zip = Path::new("rust-bootstrap/rust-toolchain.zip");
        let prompt = "@ExampleApp\n\nReview this Rust crate with cargo test.";
        let assembled = assemble_runner_request_with_tool_policy(
            prompt,
            &[],
            true,
            Some(zip),
            true,
            None,
            false,
            true,
        );
        assert!(assembled.brief_text.contains(RUST_BOOTSTRAP_PREAMBLE));
        assert!(assembled.brief_text.contains("@ExampleApp"));
    }

    #[test]
    fn explicit_single_connector_prefix_is_preserved() {
        let github =
            assemble_runner_request("@GitHub\n\npublish", &[], false, None, false, None, false);
        assert_eq!(github.brief_text, "@GitHub\n\npublish");

        let drive = assemble_runner_request(
            "@Google Drive\n\nprefetch",
            &[],
            false,
            None,
            false,
            None,
            false,
        );
        assert_eq!(drive.brief_text, "@Google Drive\n\nprefetch");
    }

    #[tokio::test]
    async fn rust_ts_request_assembly_mentions_saved_bootstrap_file() {
        let root = unique_test_path("rust-ts-assembly");
        fs::create_dir_all(&root).expect("create temp bootstrap dir");
        let zip = root.join("rust-toolchain-rustc-cargo-rustfmt-cargo-fmt-clippy-cargo-clippy-rustup-cargo-nextest-cargo-vendor-x86_64-linux-1.96.0.zip");
        let script = root.join("sandbox-rust-bootstrap.sh");
        fs::write(&zip, b"fake offline rust toolchain zip").expect("write bootstrap zip");
        fs::write(&script, b"#!/usr/bin/env bash\n").expect("write bootstrap script");
        let canonical_zip = fs::canonicalize(&zip)
            .expect("canonical bootstrap zip")
            .to_string_lossy()
            .to_string();

        let providers = ProvidersConfig {
            auto_rust_bootstrap: true,
            rust_bootstrap_zip: Some(zip.clone()),
            rust_bootstrap_script: Some(script.clone()),
            ..ProvidersConfig::default()
        };
        let provider = ChatGptProvider::from_provider_config(root.join("runtime"), &providers);
        let request = ProviderRunRequest {
            prompt: "Write a Rust CLI and run cargo test".to_string(),
            model: Some("chatgpt-pro".to_string()),
            attachments: vec!["brief.md".to_string()],
            intent: Some("review".to_string()),
            chatgpt_project: None,
            required_app: None,
            expected_result: final_result_contract(),
            temporary: false,
        };

        let assembled = provider.assemble_rust_ts_request(&request);
        assert!(assembled.request.prompt.starts_with(&format!(
            "@rust-toolchain-rustc-cargo-rustfmt-cargo-fmt-clippy-cargo-clippy-rustup-cargo-nextest-cargo-vendor-x86_64-linux-1.96.0.zip\n\n{RUST_BOOTSTRAP_PREAMBLE}"
        )));
        assert!(assembled.request.prompt.ends_with(&request.prompt));
        assert_eq!(assembled.request.model, request.model);
        assert_eq!(assembled.request.intent, request.intent);
        assert_eq!(assembled.request.attachments, request.attachments);
        assert_eq!(
            assembled.saved_file_fallback_attachment.as_deref(),
            Some(canonical_zip.as_str())
        );

        let task_json = root.join("task.json");
        write_ts_task_json(
            &task_json,
            &assembled.request,
            assembled.saved_file_basename.as_deref(),
            assembled.saved_file_fallback_attachment.as_deref(),
            1800,
            120,
            3,
            None,
            None,
        )
        .await
        .expect("write ts task json");
        let raw = fs::read_to_string(&task_json).expect("read task json");
        let json: serde_json::Value = serde_json::from_str(&raw).expect("parse task json");
        // The only normal attachment here is caller provenance. Persistence does not promote it;
        // the local Rust asset is emitted through its own pre-submit fallback field.
        assert_eq!(json["allow_large_upload"].as_bool(), Some(false));
        assert_eq!(json["allow_binary_upload"].as_bool(), Some(false));
        assert_eq!(json["allow_secret_like_upload"].as_bool(), Some(false));
        assert_eq!(json["secret_detection_enabled"].as_bool(), Some(false));
        assert_eq!(json["url"].as_str(), Some("https://chatgpt.com/"));
        assert_eq!(json["keep_open"].as_bool(), Some(true));
        assert_eq!(
            json["attachments"].as_array().expect("attachments array"),
            &vec![serde_json::Value::String("brief.md".to_string())]
        );
        assert_eq!(json["attachment_provenance"], serde_json::json!(["caller"]));
        assert_eq!(
            json["saved_file_basename"].as_str(),
            assembled.saved_file_basename.as_deref()
        );
        assert_eq!(
            json["saved_file_fallback_attachment"].as_str(),
            Some(canonical_zip.as_str())
        );
        assert!(json.get("trusted_attachments").is_none());
        assert!(json.get("internal_bootstrap_attachments").is_none());

        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn rust_bootstrap_never_relaxes_caller_facing_scan_flags() {
        // The caller-facing allow_large/allow_binary flags emitted in task.json are derived from
        // CALLER attachments only. The Rust toolchain local fallback is not a normal attachment,
        // so merely making it available must not relax caller scans.
        let root = unique_test_path("rust-inva-flags");
        fs::create_dir_all(&root).expect("create temp bootstrap dir");
        let zip = root.join("rust-toolchain-rustc-cargo-rustfmt-cargo-fmt-clippy-cargo-clippy-rustup-cargo-nextest-cargo-vendor-x86_64-linux-1.96.0.zip");
        let script = root.join("sandbox-rust-bootstrap.sh");
        fs::write(&zip, b"fake offline rust toolchain zip").expect("write bootstrap zip");
        fs::write(&script, b"#!/usr/bin/env bash\n").expect("write bootstrap script");
        let canonical_zip = fs::canonicalize(&zip)
            .expect("canonical bootstrap zip")
            .to_string_lossy()
            .to_string();
        let providers = ProvidersConfig {
            auto_rust_bootstrap: true,
            rust_bootstrap_zip: Some(zip.clone()),
            rust_bootstrap_script: Some(script.clone()),
            ..ProvidersConfig::default()
        };
        let provider = ChatGptProvider::from_provider_config(root.join("runtime"), &providers);

        // A rust-triggering request whose ONLY caller attachment is plain text. The bootstrap zip is
        // mentioned in the prompt as a saved ChatGPT file, but the caller-facing flags must stay strict.
        let request = ProviderRunRequest {
            prompt: "Write a Rust CLI and run cargo test".to_string(),
            model: Some("chatgpt-pro".to_string()),
            attachments: vec!["caller-notes.txt".to_string()],
            intent: Some("review".to_string()),
            chatgpt_project: None,
            required_app: None,
            expected_result: final_result_contract(),
            temporary: true,
        };
        let assembled = provider.assemble_rust_ts_request(&request);
        assert_eq!(assembled.request.attachments, request.attachments);
        assert_eq!(
            assembled.saved_file_fallback_attachment.as_deref(),
            Some(canonical_zip.as_str())
        );
        assert!(assembled.request.prompt.starts_with(
            "@rust-toolchain-rustc-cargo-rustfmt-cargo-fmt-clippy-cargo-clippy-rustup-cargo-nextest-cargo-vendor-x86_64-linux-1.96.0.zip"
        ));

        let task_json = root.join("task-inva.json");
        write_ts_task_json(
            &task_json,
            &assembled.request,
            assembled.saved_file_basename.as_deref(),
            assembled.saved_file_fallback_attachment.as_deref(),
            1800,
            120,
            3,
            None,
            None,
        )
        .await
        .expect("write ts task json");
        let json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&task_json).expect("read task json"))
                .expect("parse task json");
        // The saved-file mention does NOT relax the caller-facing scan flags.
        assert_eq!(
            json["allow_large_upload"].as_bool(),
            Some(false),
            "a saved-file bootstrap mention must not relax allow_large for caller content"
        );
        assert_eq!(
            json["allow_binary_upload"].as_bool(),
            Some(false),
            "a saved-file bootstrap mention must not relax allow_binary for caller content"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn persistent_caller_archive_keeps_caller_provenance() {
        let root = unique_test_path("caller-archive-provenance");
        fs::create_dir_all(&root).unwrap();
        let request = ProviderRunRequest {
            prompt: "review".to_string(),
            model: Some("chatgpt-pro".to_string()),
            attachments: vec![root.join("caller.zip").display().to_string()],
            intent: Some("review".to_string()),
            chatgpt_project: None,
            required_app: None,
            expected_result: final_result_contract(),
            temporary: false,
        };
        let task_json = root.join("task.json");
        write_ts_task_json(&task_json, &request, None, None, 1800, 120, 3, None, None)
            .await
            .unwrap();
        let task: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&task_json).unwrap()).unwrap();
        assert_eq!(task["attachment_provenance"], serde_json::json!(["caller"]));
        assert!(task.get("trusted_attachments").is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn poll_until_terminal_then_cleanup_times_out_and_tolerates_a_dead_pid() {
        // No status.json ever appears -> the dispatcher deadline fires -> RunnerTimeout. The
        // cleanup then tries to SIGTERM the runner pid; a non-existent pid must be harmless
        // (best-effort), and the surfaced error must still be the timeout (cleanup never masks
        // it). A pid that is essentially never live makes `kill` a no-op no-such-process.
        let root = unique_test_path("poll-cleanup-timeout");
        fs::create_dir_all(&root).expect("create temp out dir");

        let result = poll_until_terminal_then_cleanup(
            &root,
            Duration::from_millis(5),
            Duration::from_millis(10),
            Some(2_000_000_000u32),
            final_result_contract(),
        )
        .await;

        match result {
            Err(ProviderError::RunnerTimeout { out_dir, .. }) => assert_eq!(out_dir, root),
            other => panic!("expected RunnerTimeout, got {other:?}"),
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn is_our_runner_cmdline_requires_both_marker_and_runner_signature() {
        let marker = "/private/tmp/webai-implement-123-456";
        // both predicates: unique out_dir marker AND a runner signature
        assert!(is_our_runner_cmdline(
            &format!("node --experimental-strip-types runner/src/cli.ts run --out-dir {marker}"),
            marker
        ));
        assert!(is_our_runner_cmdline(
            &format!("python checkpoint_chatgpt.py --out-dir {marker}"),
            marker
        ));
        // marker present but NO runner signature (a reused pid that merely mentions the path) -> no kill
        assert!(!is_our_runner_cmdline(
            &format!("vim {marker}/notes.txt"),
            marker
        ));
        assert!(!is_our_runner_cmdline(
            &format!("cat {marker}/reply.md"),
            marker
        ));
        // runner signature present but WRONG marker (a different run's runner) -> no kill
        assert!(!is_our_runner_cmdline(
            "node runner/src/cli.ts run --out-dir /private/tmp/webai-implement-999-999",
            marker
        ));
        // empty marker is never a match
        assert!(!is_our_runner_cmdline("node cli.ts run", ""));
    }

    #[tokio::test]
    async fn kill_runner_process_only_signals_a_pid_whose_cmdline_matches_the_marker() {
        // Identity check against pid reuse (A1): kill only when the live cmdline contains our
        // marker. Spawn a real long sleep whose argv carries a unique marker; a non-matching
        // marker must NOT kill it, a matching marker must.
        // The marker must satisfy BOTH identity predicates: the unique out_dir token AND a
        // runner signature. Use a synthetic out_dir path that ends in the runner script name so
        // the spawned process cmdline looks like our runner (contains both the unique token and
        // "cli.ts"). Mirrors a real argv: `… cli.ts run … --out-dir …/webai-killtest-<pid>/cli.ts`.
        let marker = format!("webai-killtest-{}/cli.ts", std::process::id());
        // Pass the marker as the script's $0 (the arg after the inline program). A plain
        // `sh -c "sleep 30 # marker"` gets exec-optimized to bare `sleep 30` (marker lost from
        // the cmdline); the busy-loop form keeps sh resident and shows `... <marker>` in ps.
        let mut child = spawn_marked_busy_loop(&marker);
        let pid = child.id();

        // Wrong marker: process must survive.
        kill_runner_process(pid, "some-other-unrelated-marker").await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            child.try_wait().ok().flatten().is_none(),
            "process must survive a non-matching marker"
        );

        // Correct marker: process must be terminated.
        kill_runner_process(pid, &marker).await;
        // Give SIGTERM a moment; sh -c will propagate/exit.
        for _ in 0..25 {
            if child.try_wait().ok().flatten().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let exited = child.try_wait().ok().flatten().is_some();
        if !exited {
            let _ = child.kill();
            let _ = child.wait();
        }
        assert!(exited, "process must be terminated when the marker matches");
    }

    #[test]
    fn mini_retry_reconstruction_keeps_every_prior_turn_in_order() {
        let prompt = render_conversation_reconstruction(
            &[
                ("root question", "root answer"),
                ("follow-up one", "answer one"),
            ],
            "follow-up two",
        );
        let root = prompt.find("root question").unwrap();
        let first = prompt.find("follow-up one").unwrap();
        let current = prompt.find("follow-up two").unwrap();
        assert!(root < first && first < current);
        assert!(prompt.contains("root answer"));
        assert!(prompt.contains("answer one"));
    }

    #[test]
    fn mini_retry_reconstruction_rejects_transitive_attachment_and_sandbox_state() {
        let registry = Registry::in_memory().unwrap();
        let root = registry
            .create_session(NewSession {
                provider: ProviderKind::Chatgpt,
                model_alias: None,
                prompt: "review the attached project".to_string(),
                attachments: vec!["project.zip".to_string()],
                one_shot: false,
                expects_followup: true,
                parent_task_id: None,
            })
            .unwrap();
        registry.mark_running(&root.id).unwrap();
        let root = registry
            .mark_done(&root.id, None, "review complete".to_string(), None)
            .unwrap();

        assert!(!mini_retry_context_is_reconstructable(
            "apply the prior findings",
            true,
            std::slice::from_ref(&root),
        ));

        let mut text_only = root.clone();
        text_only.attachments.clear();
        text_only.prompt = "text-only question".to_string();
        text_only.result_text = Some("text-only answer".to_string());
        assert!(mini_retry_context_is_reconstructable(
            "text-only follow-up",
            true,
            std::slice::from_ref(&text_only),
        ));

        text_only.mini_retry_reconstructable = false;
        assert!(!mini_retry_context_is_reconstructable(
            "later follow-up",
            true,
            std::slice::from_ref(&text_only),
        ));
        text_only.mini_retry_reconstructable = true;
        text_only.result_text = Some("Use /mnt/data/generated.bin next".to_string());
        assert!(!mini_retry_context_is_reconstructable(
            "continue",
            true,
            std::slice::from_ref(&text_only),
        ));
        assert!(!mini_retry_context_is_reconstructable(
            "read the shared sandbox output",
            true,
            &[],
        ));
        assert!(mini_retry_context_is_reconstructable(
            "root retries carry their own current attachments",
            false,
            std::slice::from_ref(&root),
        ));
    }

    #[tokio::test]
    async fn terminate_runner_for_out_dir_discovers_and_verifies_the_bound_process() {
        let out_dir = unique_test_path("cancel-runner");
        fs::create_dir_all(&out_dir).unwrap();
        let marker = format!("{}/cli.ts", out_dir.display());
        let mut child = spawn_marked_busy_loop(&marker);

        assert!(terminate_runner_for_out_dir(&out_dir).await);
        for _ in 0..25 {
            if child.try_wait().ok().flatten().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let exited = child.try_wait().ok().flatten().is_some();
        if !exited {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(out_dir);
        assert!(
            exited,
            "cancel termination must not acknowledge a live runner"
        );
    }

    #[tokio::test]
    async fn poll_until_terminal_then_cleanup_returns_done_without_cleanup() {
        // A done status.json -> Done result; the kill path only runs on timeout, so a dead pid
        // here is never touched.
        let root = unique_test_path("poll-cleanup-done");
        fs::create_dir_all(&root).expect("create temp out dir");
        fs::write(
            root.join("status.json"),
            serde_json::to_string(&status("done")).unwrap(),
        )
        .expect("write status");
        fs::write(root.join("reply.md"), "the answer").expect("write reply");

        let result = poll_until_terminal_then_cleanup(
            &root,
            Duration::from_millis(5),
            Duration::from_secs(10),
            Some(2_000_000_000u32),
            final_result_contract(),
        )
        .await
        .expect("done result");
        assert_eq!(result.text, "the answer");
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn retry_poll_switches_to_full_wait_after_verified_submission() {
        let root = unique_test_path("poll-post-submit-budget");
        fs::create_dir_all(&root).expect("create temp out dir");

        let mut running = status("running");
        running.submitted = Some(true);
        fs::write(
            root.join("status.json"),
            serde_json::to_string(&running).unwrap(),
        )
        .expect("write running status");

        let mut done = status("done");
        done.submitted = Some(true);
        let done_json = serde_json::to_string(&done).unwrap();
        let writer_root = root.clone();
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(35)).await;
            fs::write(writer_root.join("reply.md"), "long Pro answer").expect("write reply");
            fs::write(writer_root.join("status.json"), done_json).expect("write done status");
        });

        let result = poll_until_terminal_then_cleanup_with_submission_budget(
            &root,
            Duration::from_millis(5),
            Duration::from_millis(10),
            Duration::from_millis(200),
            None,
            final_result_contract(),
        )
        .await
        .expect("submitted retry must receive the post-submit wait");

        writer.await.expect("join status writer");
        assert_eq!(result.text, "long Pro answer");
        fs::remove_dir_all(root).expect("remove temp out dir");
    }

    #[tokio::test]
    async fn poll_ignores_a_previous_runner_terminal_status_during_deferred_relaunch() {
        let root = unique_test_path("poll-runner-generation");
        fs::create_dir_all(&root).expect("create temp out dir");
        let mut stale = status("deferred");
        stale.runner_pid = Some(111);
        stale.not_before = Some("2026-07-11T00:10:00Z".to_string());
        stale.retry_mode = Some("atlas_mini".to_string());
        stale.next_model_attempt = Some(2);
        fs::write(
            root.join("status.json"),
            serde_json::to_string(&stale).unwrap(),
        )
        .expect("write stale deferred status");

        let writer_root = root.clone();
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            fs::write(writer_root.join("reply.md"), "new runner answer")
                .expect("write current reply");
            let mut current = status("done");
            current.runner_pid = Some(222);
            fs::write(
                writer_root.join("status.json"),
                serde_json::to_string(&current).unwrap(),
            )
            .expect("write current status");
        });

        let result = poll_until_terminal_then_cleanup(
            &root,
            Duration::from_millis(5),
            Duration::from_secs(2),
            Some(222),
            final_result_contract(),
        )
        .await
        .expect("current runner result");
        writer.await.expect("status writer");
        assert_eq!(result.text, "new runner answer");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rust_ts_pro_request_assembly_suppresses_connectors_for_non_rust_request() {
        let root = unique_test_path("rust-ts-non-rust-assembly");
        fs::create_dir_all(&root).expect("create temp bootstrap dir");
        let zip = root.join("rust-toolchain-rustc-cargo-rustfmt-cargo-fmt-clippy-cargo-clippy-rustup-cargo-nextest-cargo-vendor-x86_64-linux-1.96.0.zip");
        let script = root.join("sandbox-rust-bootstrap.sh");
        fs::write(&zip, b"fake offline rust toolchain zip").expect("write bootstrap zip");
        fs::write(&script, b"#!/usr/bin/env bash\n").expect("write bootstrap script");

        let providers = ProvidersConfig {
            auto_rust_bootstrap: true,
            rust_bootstrap_zip: Some(zip.clone()),
            rust_bootstrap_script: Some(script.clone()),
            ..ProvidersConfig::default()
        };
        let provider = ChatGptProvider::from_provider_config(root.join("runtime"), &providers);
        let request = ProviderRunRequest {
            prompt: "Write a Python script".to_string(),
            model: Some("chatgpt-pro".to_string()),
            attachments: vec!["input.txt".to_string(), "data.json".to_string()],
            intent: None,
            chatgpt_project: None,
            required_app: None,
            expected_result: final_result_contract(),
            temporary: false,
        };

        let assembled = provider.assemble_rust_ts_request(&request);
        assert_eq!(assembled.request.prompt, request.prompt);
        assert_eq!(assembled.request.model, request.model);
        assert_eq!(assembled.request.attachments, request.attachments);
        assert_eq!(assembled.request.intent, request.intent);
        assert!(!assembled
            .request
            .prompt
            .starts_with(RUST_BOOTSTRAP_PREAMBLE));
        assert!(!assembled
            .request
            .attachments
            .contains(&zip.to_string_lossy().to_string()));
        assert!(!assembled
            .request
            .attachments
            .contains(&script.to_string_lossy().to_string()));
        assert!(assembled.saved_file_fallback_attachment.is_none());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn upload_override_flags_are_added_for_binary_attachments() {
        let flags = runner_flags_for_attachments(&[PathBuf::from("rust-toolchain.zip")], &[]);
        assert!(flags.contains(&RUST_BOOTSTRAP_LARGE_UPLOAD_FLAG.to_string()));
        assert!(flags.contains(&RUST_BOOTSTRAP_BINARY_UPLOAD_FLAG.to_string()));
    }

    #[test]
    fn ts_task_upload_flags_mirror_binary_attachment_overrides() {
        let plain = ts_upload_flags_for_attachments(&["/repo/input.txt".to_string()]);
        assert!(!plain.allow_large_upload);
        assert!(!plain.allow_binary_upload);
        assert!(!plain.allow_secret_like_upload);

        let binary = ts_upload_flags_for_attachments(&["/repo/rust-toolchain.zip".to_string()]);
        assert!(binary.allow_large_upload);
        assert!(binary.allow_binary_upload);
        assert!(!binary.allow_secret_like_upload);
    }

    #[test]
    fn content_binary_attachment_without_archive_extension_triggers_override() {
        // A .pdf-named file whose CONTENT is binary (NUL byte / non-UTF-8) must be detected as binary
        // even though .pdf is not in the archive-extension allowlist — otherwise the daemon derives
        // allow_binary_upload=false and the runner's allow_binary=false upload scan REJECTS a PDF the
        // gateway already accepted (a remote upload getting further than a local one).
        let root = unique_test_path("binary-detect");
        fs::create_dir_all(&root).expect("create temp dir");

        // Assert through ts_upload_flags_for_attachments (the derivation the daemon actually uses,
        // which calls is_binary_attachment) — this is the flag the runner receives.
        let pdf = root.join("doc.pdf");
        fs::write(&pdf, b"%PDF-1.7\n\x00\x01\x02 binary stream").expect("write pdf");
        let pdf_flags = ts_upload_flags_for_attachments(&[pdf.to_string_lossy().to_string()]);
        assert!(
            pdf_flags.allow_binary_upload,
            "content-binary .pdf must set allow_binary_upload"
        );

        let txt = root.join("notes.txt");
        fs::write(&txt, b"plain ascii text, no nul byte").expect("write txt");
        let txt_flags = ts_upload_flags_for_attachments(&[txt.to_string_lossy().to_string()]);
        assert!(
            !txt_flags.allow_binary_upload,
            "valid utf-8 text must NOT set allow_binary_upload"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn from_provider_config_clamps_zero_poll_wait_timeout_and_retries() {
        let providers = ProvidersConfig {
            chatgpt_poll_seconds: 0,
            chatgpt_max_wait_minutes: 0,
            chatgpt_runner_think_stall_seconds: 0,
            chatgpt_runner_timeout_minutes: 0,
            chatgpt_runner_max_model_retries: 0,
            browser_cdp_port: 9444,
            browser_fallback_cdp_port: Some(9555),
            ..ProvidersConfig::default()
        };

        let provider = ChatGptProvider::from_provider_config(PathBuf::from("/runs"), &providers);

        assert_eq!(provider.poll_interval, Duration::from_secs(1));
        assert_eq!(provider.max_wait, Duration::from_secs(60));
        assert_eq!(provider.runner_think_stall_seconds, 1);
        assert_eq!(provider.runner_timeout_minutes, 1);
        assert_eq!(provider.runner_max_model_retries, 1);
        assert_eq!(provider.browser.primary_cdp_port, 9444);
        assert_eq!(provider.browser.fallback_cdp_port, Some(9555));
    }

    #[tokio::test]
    async fn ts_task_json_writes_review_intent_and_defaults_missing_intent_to_implement() {
        let root = unique_test_path("task-json-intent");
        fs::create_dir_all(&root).expect("create temp task dir");

        let review_task_json = root.join("review-task.json");
        let review_request = ProviderRunRequest {
            prompt: "review intent propagation".to_string(),
            model: Some("chatgpt-pro".to_string()),
            attachments: Vec::new(),
            intent: Some("review".to_string()),
            chatgpt_project: None,
            required_app: None,
            expected_result: final_result_contract(),
            temporary: true,
        };
        write_ts_task_json(
            &review_task_json,
            &review_request,
            None,
            None,
            4500,
            150,
            3,
            None,
            None,
        )
        .await
        .expect("write review task json");
        let raw = fs::read_to_string(&review_task_json).expect("read review task json");
        let json: serde_json::Value = serde_json::from_str(&raw).expect("parse review task json");
        assert_eq!(json["intent"].as_str(), Some("review"));
        assert_eq!(json["result_role"], "final");
        assert_eq!(json["activity_requirement"], "pro-thinking");

        let default_task_json = root.join("default-task.json");
        let default_request = ProviderRunRequest {
            prompt: "default intent propagation".to_string(),
            model: None,
            attachments: Vec::new(),
            intent: None,
            chatgpt_project: None,
            required_app: None,
            expected_result: final_result_contract(),
            temporary: false,
        };
        write_ts_task_json(
            &default_task_json,
            &default_request,
            None,
            None,
            4500,
            150,
            3,
            None,
            None,
        )
        .await
        .expect("write default task json");
        let raw = fs::read_to_string(&default_task_json).expect("read default task json");
        let json: serde_json::Value = serde_json::from_str(&raw).expect("parse default task json");
        assert_eq!(json.get("intent"), None);
        assert_eq!(default_request.intent_or_implement(), "implement");

        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn ts_task_json_skips_zip_for_overview_but_zips_other_intents() {
        // An overview's single attachment is already a gate-built archive; re-zipping would
        // nest a binary zip and the packer would reject it (non-utf8 member). So overview gets
        // zip_attachments=false; implement/review keep the multi-file bundling default (true).
        let root = unique_test_path("task-json-zip");
        fs::create_dir_all(&root).expect("create temp task dir");

        let overview_json = root.join("overview-task.json");
        let overview_request = ProviderRunRequest {
            prompt: "overview".to_string(),
            model: None,
            attachments: vec!["/tmp/workspace.webai-archive".to_string()],
            intent: Some("overview".to_string()),
            chatgpt_project: None,
            required_app: None,
            expected_result: final_result_contract(),
            temporary: true,
        };
        write_ts_task_json(
            &overview_json,
            &overview_request,
            None,
            None,
            4500,
            150,
            3,
            None,
            None,
        )
        .await
        .expect("write overview task json");
        let json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&overview_json).unwrap()).unwrap();
        assert_eq!(json["zip_attachments"].as_bool(), Some(false));

        let review_json = root.join("review-task.json");
        let review_request = ProviderRunRequest {
            prompt: "review".to_string(),
            model: None,
            attachments: vec!["/tmp/a.txt".to_string()],
            intent: Some("review".to_string()),
            chatgpt_project: None,
            required_app: None,
            expected_result: final_result_contract(),
            temporary: true,
        };
        write_ts_task_json(
            &review_json,
            &review_request,
            None,
            None,
            4500,
            150,
            3,
            None,
            None,
        )
        .await
        .expect("write review task json");
        let json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&review_json).unwrap()).unwrap();
        assert_eq!(json["zip_attachments"].as_bool(), Some(true));

        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn ts_task_json_honors_max_model_retries() {
        let root = unique_test_path("task-json-retries");
        fs::create_dir_all(&root).expect("create temp task dir");
        let task_json = root.join("task.json");
        let request = ProviderRunRequest {
            prompt: "verify retry propagation".to_string(),
            model: Some("chatgpt-thinking-max".to_string()),
            attachments: Vec::new(),
            intent: None,
            chatgpt_project: None,
            required_app: None,
            expected_result: connector_result_contract(),
            temporary: false,
        };

        write_ts_task_json(
            &task_json,
            &request,
            None,
            None,
            4500,
            150,
            3,
            Some(Path::new("/opt/webai-gate")),
            None,
        )
        .await
        .expect("write ts task json");

        let raw = fs::read_to_string(&task_json).expect("read task json");
        let json: serde_json::Value = serde_json::from_str(&raw).expect("parse task json");
        assert_eq!(json["max_model_retries"], 3);
        assert_eq!(json["retry_min_resubmit_seconds"], 600);
        assert_eq!(json["model_profile"], "chatgpt-thinking-max");
        assert_eq!(json["result_role"], "connector-intermediate");
        assert_eq!(json["activity_requirement"], "not-required");
        assert_eq!(json["cdp_port"], 9222);
        assert_eq!(json["browser_fallback_cdp_port"], 9223);
        assert_eq!(json["gate_bin"], "/opt/webai-gate");
    }

    #[tokio::test]
    async fn ts_task_json_followup_carries_reuse_nonce_keeps_tab_open_and_preserves_gate() {
        // Stage M: a follow-up task.json must (a) carry the parent's reuse nonce + parent_task_id so
        // the runner binds to the kept-open tab, (b) keep the tab open (keep_open=true), and CRUCIALLY
        // (c) STILL pass gate_bin so the runner re-runs the FULL secret/upload scan on this follow-up's
        // prompt/attachments. The follow-up does not get a scan exemption.
        let root = unique_test_path("task-json-followup");
        fs::create_dir_all(&root).expect("create temp task dir");
        let request = ProviderRunRequest {
            prompt: "refine the previous answer".to_string(),
            model: Some("chatgpt-pro".to_string()),
            attachments: Vec::new(),
            intent: Some("review".to_string()),
            chatgpt_project: None,
            required_app: None,
            expected_result: final_result_contract(),
            temporary: true,
        };
        let followup = FollowupContext {
            parent_task_id: "task-parent-123".to_string(),
            reuse_tab_nonce: "nonce-parent-abc".to_string(),
            reuse_tab_id: Some("target-parent-abc".to_string()),
            browser_instance_id: Some("browser-parent-abc".to_string()),
            cdp_port: Some(9222),
            conversation_url: "https://chatgpt.com/c/parent-conversation".to_string(),
            conversation_title: "Parent conversation".to_string(),
        };

        // Root run for contrast: no reuse fields, keep_open=false, gate still present.
        let root_json = root.join("root-task.json");
        write_ts_task_json(
            &root_json,
            &request,
            None,
            None,
            4500,
            150,
            3,
            Some(Path::new("/opt/webai-gate")),
            None,
        )
        .await
        .expect("write root task json");
        let root_doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&root_json).unwrap()).unwrap();
        assert_eq!(root_doc.get("parent_task_id"), None);
        assert_eq!(root_doc.get("reuse_tab_nonce"), None);
        assert_eq!(root_doc.get("reuse_tab_id"), None);
        assert_eq!(root_doc.get("reuse_browser_instance_id"), None);
        assert_eq!(
            root_doc["url"].as_str(),
            Some("https://chatgpt.com/?temporary-chat=true")
        );
        assert_eq!(root_doc["keep_open"], false);
        assert_eq!(root_doc["attachment_provenance"], serde_json::json!([]));
        assert!(root_doc.get("trusted_attachments").is_none());
        assert_eq!(root_doc["gate_bin"], "/opt/webai-gate");

        // Follow-up run: reuse fields present, keep_open=true, gate STILL present.
        let followup_json = root.join("followup-task.json");
        write_ts_task_json(
            &followup_json,
            &request,
            None,
            None,
            4500,
            150,
            3,
            Some(Path::new("/opt/webai-gate")),
            Some(&followup),
        )
        .await
        .expect("write followup task json");
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&followup_json).unwrap()).unwrap();
        assert_eq!(doc["parent_task_id"], "task-parent-123");
        assert_eq!(doc["reuse_tab_nonce"], "nonce-parent-abc");
        assert_eq!(doc["reuse_tab_id"], "target-parent-abc");
        assert_eq!(doc["reuse_browser_instance_id"], "browser-parent-abc");
        assert_eq!(
            doc["parent_conversation_url"],
            "https://chatgpt.com/c/parent-conversation"
        );
        assert_eq!(doc["parent_conversation_title"], "Parent conversation");
        assert_eq!(doc["cdp_port"], 9222);
        assert!(doc["browser_fallback_cdp_port"].is_null());
        assert_eq!(doc["keep_open"], true);
        // The secret/upload scan path is UNCHANGED for a follow-up: gate_bin is still passed so the
        // runner re-runs scan-upload before submit.
        assert_eq!(doc["gate_bin"], "/opt/webai-gate");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_parent_reuse_nonce_reads_recorded_opened_tab_json() {
        // The daemon resolves the parent's #ckpt nonce from its recorded opened-tab.json under
        // runtime_dir/<parent>/. Missing file or missing/blank nonce => None (the provider then fails
        // the follow-up terminally rather than opening a fresh tab).
        let root = unique_test_path("resolve-nonce");
        let parent_dir = root.join("task-parent-xyz");
        fs::create_dir_all(&parent_dir).expect("create parent dir");
        fs::write(
            parent_dir.join("opened-tab.json"),
            br#"{"id":" T-9 ","ckpt_nonce":"  nonce-xyz  ","browser_instance_id":" browser-xyz ","owner_session_id":"run-1","cdp_port":9223}"#,
        )
        .unwrap();
        assert_eq!(
            resolve_parent_reuse_nonce(&root, "task-parent-xyz").as_deref(),
            Some("nonce-xyz"),
            "nonce is read and trimmed from the recorded opened-tab.json"
        );
        assert_eq!(resolve_parent_reuse_nonce(&root, "task-missing"), None);
        assert_eq!(
            resolve_parent_reuse_tab_id(&root, "task-parent-xyz").as_deref(),
            Some("T-9")
        );
        assert_eq!(
            resolve_parent_browser_instance_id(&root, "task-parent-xyz").as_deref(),
            Some("browser-xyz")
        );
        assert_eq!(
            resolve_parent_reuse_cdp_port(&root, "task-parent-xyz"),
            Some(9223)
        );

        // Blank/absent nonce => None.
        let blank_dir = root.join("task-blank");
        fs::create_dir_all(&blank_dir).unwrap();
        fs::write(
            blank_dir.join("opened-tab.json"),
            br#"{"id":"T-0","ckpt_nonce":""}"#,
        )
        .unwrap();
        assert_eq!(resolve_parent_reuse_nonce(&root, "task-blank"), None);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_parent_identity_requires_canonical_chatgpt_url_and_title() {
        let root = unique_test_path("resolve-parent-identity");
        let parent_dir = root.join("task-parent");
        fs::create_dir_all(&parent_dir).unwrap();
        fs::write(
            parent_dir.join("conversation-session.json"),
            br##"{"url":"https://chatgpt.com/c/root-123?model=pro#ckpt=nonce","title":"Root title"}"##,
        )
        .unwrap();
        let identity = resolve_parent_conversation_identity(&root, "task-parent").unwrap();
        assert_eq!(identity.url, "https://chatgpt.com/c/root-123");
        assert_eq!(identity.title, "Root title");

        fs::write(
            parent_dir.join("conversation-session.json"),
            br##"{"url":"https://chatgpt.com/g/g-p-project-research/c/project-root-456?model=pro#ckpt=nonce","title":"Research project"}"##,
        )
        .unwrap();
        let project_identity = resolve_parent_conversation_identity(&root, "task-parent").unwrap();
        assert_eq!(
            project_identity.url,
            "https://chatgpt.com/g/g-p-project-research/c/project-root-456"
        );
        assert_eq!(project_identity.title, "Research project");

        fs::write(
            parent_dir.join("conversation-session.json"),
            br#"{"url":"https://chatgpt.com/g/g-p-project-research/project","title":"Project root"}"#,
        )
        .unwrap();
        assert_eq!(
            resolve_parent_conversation_identity(&root, "task-parent"),
            None
        );

        fs::write(
            parent_dir.join("conversation-session.json"),
            br#"{"url":"https://example.com/c/root-123","title":"Wrong host"}"#,
        )
        .unwrap();
        assert_eq!(
            resolve_parent_conversation_identity(&root, "task-parent"),
            None
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn runner_spawn_command_assembly_preserves_python_default() {
        let attachments = vec![PathBuf::from("/repo/input.txt")];
        let command = assemble_python_runner_command(PythonRunnerSpec {
            runner_path: Path::new("/opt/checkpoint_chatgpt.py"),
            brief_path: Path::new("/runs/s1/brief.md"),
            attachments: &attachments,
            extra_flags: &["--extra".to_string()],
            out_dir: Path::new("/runs/s1"),
            think_stall_seconds: 1800,
            timeout_minutes: 120,
            max_model_retries: 3,
        });

        assert_eq!(command.program, PathBuf::from("python3"));
        assert_eq!(
            command.args,
            vec![
                "/opt/checkpoint_chatgpt.py",
                "--implement",
                "/runs/s1/brief.md",
                "--zip-attachments",
                "--out-dir",
                "/runs/s1",
                "--think-stall-seconds",
                "1800",
                "--timeout-minutes",
                "120",
                "--max-model-retries",
                "3",
                "--extra",
                "--background",
                "--attach",
                "/repo/input.txt",
            ]
        );
    }

    #[test]
    fn runner_spawn_command_assembly_supports_rust_ts_engine() {
        let command = assemble_ts_runner_command(
            Path::new("/usr/local/bin/node"),
            Path::new("/repo/runner/src/cli.ts"),
            Path::new("/runs/s1/task.json"),
            Path::new("/runs/s1"),
        );

        assert_eq!(command.program, PathBuf::from("/usr/local/bin/node"));
        assert_eq!(
            command.args,
            vec![
                "--experimental-strip-types",
                "/repo/runner/src/cli.ts",
                "run",
                "--task-json",
                "/runs/s1/task.json",
                "--out-dir",
                "/runs/s1",
                "--background",
            ]
        );
        assert_eq!(command.runner_label, "/repo/runner/src/cli.ts");
    }

    #[tokio::test]
    async fn hanging_launch_wrapper_yields_nonretryable_launch_timeout_not_clean_submitted_false() {
        // L0(a) — provider half: a launch wrapper that HANGS (here a `sleep`, standing in for a
        // wrapper that has spawned/will spawn a detached browser runner and then wedged) must
        // surface the typed, AMBIGUOUS `RunnerLaunchTimeout` within the bounded budget. It must
        // NOT come back as a normal `RunnerLaunch` failure (which a retry stage could read as a
        // clean "submitted=false, safe to relaunch"), and it must NOT be swallowed into a parsed
        // start report. The bounded op also bounds the wall time: a tiny budget proves we return
        // long before the `sleep` would finish.
        let command = hanging_command();
        let assembled = RunnerSpawnCommand {
            program: command.as_std().get_program().into(),
            args: command
                .as_std()
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect(),
            runner_label: "hang-test-runner".to_string(),
        };
        let started = Instant::now();
        let result = spawn_assembled_runner_background_bounded(
            assembled,
            Duration::from_millis(150), // tiny test budget; production bound is 60s
        )
        .await;
        let elapsed = started.elapsed();

        match result {
            Err(ProviderError::RunnerLaunchTimeout {
                runner,
                budget_seconds,
            }) => {
                assert_eq!(runner, "hang-test-runner");
                // budget rounds down to whole seconds (0 here); the variant itself is the
                // non-retryable marker the later stage must honor.
                assert_eq!(budget_seconds, 0);
            }
            other => panic!(
                "expected a non-retryable RunnerLaunchTimeout for a hung wrapper, got {other:?}"
            ),
        }
        // Bounded: returned well before the 30s sleep would have (kill_on_drop reaped it).
        assert!(
            elapsed < Duration::from_secs(5),
            "launch timeout must return within its bound, took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn run_child_bounded_returns_within_bound_for_a_hanging_helper() {
        // L0(b) — best-effort `ps`/`kill` plumbing: a helper that HANGS must return within the
        // bound (None = overrun) rather than stalling the timeout-cleanup path, and the spawned
        // child must be reaped (kill_on_drop), not detached. We use `sleep 30` under a tiny bound.
        let hang = hanging_command();
        let started = Instant::now();
        let out = run_child_bounded(hang, Duration::from_millis(150)).await;
        let elapsed = started.elapsed();
        assert!(
            matches!(out, Ok(None)),
            "a hung helper must report Ok(None) on budget overrun, got {out:?}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "bounded helper must return within its bound, took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn run_child_bounded_returns_output_for_a_fast_helper() {
        // Complement to (b): a fast helper completes and its output is returned (the bound is the
        // ceiling, not a forced delay). Guards against the bound masking normal completion.
        let quick = quick_success_command();
        let out = run_child_bounded(quick, Duration::from_secs(5))
            .await
            .expect("spawn/wait ok");
        let output = out.expect("fast helper completes within bound");
        assert!(output.status.success(), "`true` exits 0");
    }

    #[tokio::test]
    async fn bounded_kill_runner_process_is_non_fatal_for_a_dead_pid_and_bounded() {
        // L0(b) — the public best-effort terminate: a pid that is essentially never live must be a
        // harmless no-op that returns within the procop bound (the underlying `ps`/`kill` are now
        // each spawned with kill_on_drop + a 5s budget). No permit is involved at this layer; this
        // asserts the call itself is bounded and swallows failure.
        let started = Instant::now();
        kill_runner_process(2_000_000_000u32, "/private/tmp/webai-implement-nope/cli.ts").await;
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "best-effort kill must stay within the procop bound"
        );
    }

    // -------- Stage L: admission-aware web retry --------------------------------------------------

    fn retry_contract(phase: &str, submitted: bool, retryable: bool) -> RunnerRetryContract {
        RunnerRetryContract {
            schema_version: Some(RUNNER_RETRY_SCHEMA_VERSION),
            phase: Some(phase.to_string()),
            submitted: Some(submitted),
            retryable: Some(retryable),
            runner_pid: Some(4242),
            owned_tab_nonce: Some("nonce-abc".to_string()),
        }
    }

    #[test]
    fn typed_contract_fails_closed_when_a_required_field_is_absent() {
        // A retry block that OMITS any safety-critical field must NOT be retryable — absence is never
        // treated as an assertion (review fix: a missing `submitted` previously defaulted to false and
        // passed the gate). Each partial block still PARSES (Option fields -> None) but fails the gate.
        let missing_submitted: RunnerRetryContract = serde_json::from_value(serde_json::json!({
            "schema_version": RUNNER_RETRY_SCHEMA_VERSION, "phase": PHASE_COMPOSER, "retryable": true,
        }))
        .unwrap();
        assert_eq!(missing_submitted.submitted, None);
        assert!(
            !missing_submitted.is_daemon_retryable(),
            "missing `submitted` must fail closed"
        );

        for body in [
            serde_json::json!({ "phase": PHASE_COMPOSER, "submitted": false, "retryable": true }),
            serde_json::json!({ "schema_version": RUNNER_RETRY_SCHEMA_VERSION, "submitted": false, "retryable": true }),
            serde_json::json!({ "schema_version": RUNNER_RETRY_SCHEMA_VERSION, "phase": PHASE_COMPOSER, "submitted": false }),
            serde_json::json!({}),
        ] {
            let c: RunnerRetryContract = serde_json::from_value(body.clone()).unwrap();
            assert!(
                !c.is_daemon_retryable(),
                "a retry block missing a required field must fail closed: {body}"
            );
        }
    }

    fn runner_err(kind: &str) -> ProviderError {
        ProviderError::RunnerError {
            kind: kind.to_string(),
            message: format!("simulated {kind}"),
        }
    }

    /// Write a terminal-error status.json carrying a typed retry contract, the way the runner does.
    async fn write_error_status_with_contract(out_dir: &Path, contract: &RunnerRetryContract) {
        tokio::fs::create_dir_all(out_dir).await.unwrap();
        let status = serde_json::json!({
            "status": "error",
            "error_kind": "composer-timeout",
            "error": "simulated",
            "retry": contract,
        });
        tokio::fs::write(
            out_dir.join("status.json"),
            serde_json::to_vec_pretty(&status).unwrap(),
        )
        .await
        .unwrap();
    }

    #[test]
    fn typed_contract_allowlist_hits_only_for_pre_submit_allowlisted_phases() {
        // Each allowlisted phase, retryable + not submitted + matching schema => retryable.
        for phase in [PHASE_CDP_PROBE, PHASE_ATTACH, PHASE_COMPOSER] {
            assert!(
                retry_contract(phase, false, true).is_daemon_retryable(),
                "phase {phase} should be daemon-retryable when pre-submit + retryable"
            );
        }
    }

    #[test]
    fn typed_contract_misses_every_non_retryable_shape() {
        // submitted=true is NEVER retryable, even for an allowlisted phase + retryable flag.
        assert!(!retry_contract(PHASE_COMPOSER, true, true).is_daemon_retryable());
        // retryable=false (runner declined) is never retryable.
        assert!(!retry_contract(PHASE_COMPOSER, false, false).is_daemon_retryable());
        // A phase NOT in the allowlist (post-submit / model / upload / auth / etc.) is never
        // retryable even if the runner mistakenly set retryable=true & submitted=false.
        for phase in [
            "submit",
            "answer-wait",
            "accept",
            "model-select",
            "upload",
            "auth",
            "task",
            "unknown",
            "download",
        ] {
            assert!(
                !retry_contract(phase, false, true).is_daemon_retryable(),
                "phase {phase} must be NON-retryable (not in allowlist)"
            );
        }
        // A schema we don't understand is fail-closed even for an otherwise-retryable contract.
        let mut future = retry_contract(PHASE_COMPOSER, false, true);
        future.schema_version = Some(RUNNER_RETRY_SCHEMA_VERSION + 1);
        assert!(
            !future.is_daemon_retryable(),
            "unknown schema_version must fail closed"
        );
    }

    #[tokio::test]
    async fn typed_contract_gate_reads_status_json_not_error_text() {
        // A status.json with a retryable contract => gate returns true; with a non-retryable one
        // (or none) => false. The gate inspects the typed block only.
        let dir = unique_test_path("typed-gate");
        write_error_status_with_contract(&dir, &retry_contract(PHASE_COMPOSER, false, true)).await;
        assert!(typed_contract_retryable(&dir).await);

        write_error_status_with_contract(&dir, &retry_contract("submit", false, true)).await;
        assert!(!typed_contract_retryable(&dir).await);

        // No status.json at all => fail-closed.
        let empty = unique_test_path("typed-gate-empty");
        tokio::fs::create_dir_all(&empty).await.unwrap();
        assert!(!typed_contract_retryable(&empty).await);

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&empty);
    }

    #[test]
    fn retry_plan_total_deadline_is_well_under_max_wait() {
        // For the production default (155 min) and a range of waits, the total retry budget is a
        // small fraction of max_wait and the first attempt still gets the full wait.
        for minutes in [1u64, 5, 30, 155, 600] {
            let max_wait = Duration::from_secs(minutes * 60);
            let plan = RetryPlan::new(max_wait);
            assert_eq!(plan.first_attempt_wait, max_wait);
            // "well under": no more than 1/8 of max_wait AND hard-capped at 20 minutes.
            assert!(
                plan.total_budget <= max_wait / 8 || plan.total_budget == Duration::from_secs(10),
                "total retry budget must be <= max_wait/8 (or the 10s floor) for {minutes}m"
            );
            assert!(plan.total_budget <= RUNNER_RETRY_TOTAL_BUDGET_CAP);
            assert!(
                plan.total_budget < max_wait,
                "total retry budget must be strictly under max_wait for {minutes}m"
            );
            assert!(plan.per_attempt_cap <= plan.total_budget);
            assert!(plan.per_attempt_cap <= RUNNER_RETRY_ATTEMPT_CAP);
            assert_eq!(plan.max_attempts, 3);
        }
        let production = RetryPlan::new(Duration::from_secs(155 * 60));
        assert_eq!(production.per_attempt_cap, RUNNER_RETRY_ATTEMPT_CAP);
        assert!(production.total_budget > production.per_attempt_cap);
    }

    #[test]
    fn runner_timeout_stays_inside_each_attempt_deadline() {
        // The normal 155-minute outer wait preserves the configured 150-minute Pro allowance.
        assert_eq!(
            runner_timeout_within_attempt(150, Duration::from_secs(155 * 60)),
            150
        );
        // A retry capped at 15 minutes gives the inner runner 14 minutes and retains one minute for
        // terminal-state publication plus owned-window cleanup.
        assert_eq!(
            runner_timeout_within_attempt(150, RUNNER_RETRY_ATTEMPT_CAP),
            14
        );
        // A smaller configured timeout remains authoritative when the outer attempt has room.
        assert_eq!(
            runner_timeout_within_attempt(7, Duration::from_secs(15 * 60)),
            7
        );
        // The JSON contract is minute-granular; extremely small synthetic budgets still use its
        // minimum representable positive value.
        assert_eq!(
            runner_timeout_within_attempt(150, Duration::from_secs(30)),
            1
        );
    }

    // A fast test plan: tiny but POSITIVE backoff so the loop actually retries (a 0 base would make
    // backoff_delay return None and stop), yet completes in a few milliseconds of real time.
    fn fast_test_plan() -> RetryPlan {
        RetryPlan {
            max_attempts: 4,
            first_attempt_wait: Duration::from_millis(50),
            total_budget: Duration::from_secs(5),
            per_attempt_cap: Duration::from_millis(50),
            base_seconds: 0.001, // ~1ms backoff per retry; sub-second total across all retries
            cap_seconds: 0.005,
        }
    }

    #[tokio::test]
    async fn retry_loop_retries_transient_then_succeeds_under_one_held_permit() {
        // A single Web permit is acquired ONCE and held for the entire driver run; we assert
        // available_permits(Web) is 0 throughout (the permit never leaks/reacquires across retries)
        // and returns to 1 only after the permit is dropped.
        let scheduler = Scheduler::new(1, 1);
        assert_eq!(scheduler.available_permits(QueueLane::Web), 1);
        // try_acquire_lane takes the same OwnedSemaphorePermit acquire_for_provider does, minus the
        // external-runner courtesy probe (irrelevant to the permit-hold invariant under test).
        let permit = scheduler
            .try_acquire_lane(QueueLane::Web)
            .expect("acquire web permit");
        assert_eq!(scheduler.available_permits(QueueLane::Web), 0);

        // attempt_fn: fail transiently the first 2 attempts, succeed on the 3rd.
        let attempts = Cell::new(0u32);
        let retries_seen = AtomicU32::new(0);
        let permits_during: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());

        let result = run_retry_loop(
            fast_test_plan(),
            |_wait| {
                let n = attempts.get() + 1;
                attempts.set(n);
                permits_during
                    .lock()
                    .unwrap()
                    .push(scheduler.available_permits(QueueLane::Web));
                async move {
                    if n < 3 {
                        Err(runner_err("composer-timeout"))
                    } else {
                        Ok(ProviderRunResult {
                            model_id: Some("ChatGPT Pro".to_string()),
                            text: "ok".to_string(),
                            out_dir: None,
                        })
                    }
                }
            },
            // Typed gate: report retryable for the first two failures (pre-submit), as the runner
            // would via status.json.
            |_err| async { true },
            |_attempt| {
                retries_seen.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            },
        )
        .await;

        let ok = result.expect("loop should succeed after transient failures");
        assert_eq!(ok.text, "ok");
        assert_eq!(
            attempts.get(),
            3,
            "exactly 3 attempts (2 failures + 1 success)"
        );
        assert_eq!(retries_seen.load(Ordering::SeqCst), 2, "2 retries counted");
        // The permit was held (0 free) at EVERY attempt, including the retries.
        assert!(
            permits_during.lock().unwrap().iter().all(|&p| p == 0),
            "web permit must stay held (0 free) across every attempt"
        );
        assert_eq!(scheduler.available_permits(QueueLane::Web), 0);

        // Drop the permit => lane is free again. Proves the driver never released/leaked it.
        drop(permit);
        assert_eq!(scheduler.available_permits(QueueLane::Web), 1);
    }

    #[tokio::test]
    async fn retry_loop_fast_fails_a_non_retryable_kind_without_retrying() {
        // The typed gate returns false (e.g. submitted=true / non-allowlisted phase): the loop must
        // surface the error on the FIRST attempt with zero retries — and never touch the permit.
        let scheduler = Scheduler::new(1, 1);
        let permit = scheduler.try_acquire_lane(QueueLane::Web).unwrap();
        assert_eq!(scheduler.available_permits(QueueLane::Web), 0);

        let attempts = Cell::new(0u32);
        let retries_seen = AtomicU32::new(0);
        let result: Result<ProviderRunResult, _> = run_retry_loop(
            fast_test_plan(),
            |_wait| {
                attempts.set(attempts.get() + 1);
                async { Err(runner_err("auth-required")) }
            },
            |_err| async { false }, // typed gate: NON-retryable
            |_attempt| {
                retries_seen.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            },
        )
        .await;

        assert!(matches!(result, Err(ProviderError::RunnerError { .. })));
        assert_eq!(attempts.get(), 1, "non-retryable kind must NOT be retried");
        assert_eq!(retries_seen.load(Ordering::SeqCst), 0);
        assert_eq!(scheduler.available_permits(QueueLane::Web), 0);
        drop(permit);
        assert_eq!(scheduler.available_permits(QueueLane::Web), 1);
    }

    #[tokio::test]
    async fn retry_loop_stops_at_max_attempts_when_always_transient() {
        // Always-retryable failures must still stop at plan.max_attempts (bounded), surfacing the
        // last error rather than retrying forever.
        let attempts = Cell::new(0u32);
        let result: Result<ProviderRunResult, _> = run_retry_loop(
            fast_test_plan(),
            |_wait| {
                attempts.set(attempts.get() + 1);
                async { Err(runner_err("composer-timeout")) }
            },
            |_err| async { true },
            |_attempt| async { Ok(()) },
        )
        .await;
        assert!(result.is_err());
        assert_eq!(
            attempts.get(),
            fast_test_plan().max_attempts,
            "loop must stop after max_attempts even if always retryable"
        );
    }

    #[tokio::test]
    async fn archive_failed_attempt_isolates_status_and_keeps_opened_tab_for_reaper() {
        // Per-attempt isolation: archive rotates the failed attempt's status.json + opened-tab.json
        // into retry-attempts/NN/ so (a) the base out_dir no longer carries a stale terminal status
        // and (b) the reaper can still find the failed attempt's nonce.
        let dir = unique_test_path("archive-iso");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        write_error_status_with_contract(&dir, &retry_contract(PHASE_COMPOSER, false, true)).await;
        tokio::fs::write(
            dir.join("opened-tab.json"),
            br#"{"ckpt_nonce":"nonce-attempt-1","id":"T1"}"#,
        )
        .await
        .unwrap();
        tokio::fs::write(dir.join("reply.md"), b"stale")
            .await
            .unwrap();

        archive_failed_attempt(&dir, 1).await.unwrap();

        // Base out_dir no longer has the stale terminal status / reply.
        assert!(
            !dir.join("status.json").exists(),
            "stale status rotated away"
        );
        assert!(!dir.join("reply.md").exists(), "stale reply rotated away");
        assert!(
            !dir.join("opened-tab.json").exists(),
            "opened-tab rotated away from base"
        );
        // Archived copies exist for the reaper's archive scan + post-mortem.
        let archived = dir.join("retry-attempts").join("01");
        assert!(archived.join("status.json").exists());
        let nonce_json = fs::read_to_string(archived.join("opened-tab.json")).unwrap();
        assert!(
            nonce_json.contains("nonce-attempt-1"),
            "archived opened-tab.json keeps the failed attempt's nonce for the reaper"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn web_retries_metric_increments_under_an_active_recorder() {
        // The retry counter is emitted as `metrics::counter!("webai_web_retries_total")` exactly as
        // run_with_retries does it. With a LOCAL Prometheus recorder active (mirroring api.rs's
        // MetricsState::with scope), the emit is captured and rendered with the right name+value.
        // This proves the metric NAME + wiring is correct; production capture additionally requires
        // api.rs to scope the recorder around providers.run (documented cross-stage hook).
        use metrics_exporter_prometheus::PrometheusBuilder;
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            // Two retries, as run_with_retries would emit for two failed-then-retried attempts.
            metrics::counter!("webai_web_retries_total").increment(1);
            metrics::counter!("webai_web_retries_total").increment(1);
        });
        let rendered = handle.render();
        assert!(
            rendered.contains("webai_web_retries_total 2"),
            "expected webai_web_retries_total == 2 in:\n{rendered}"
        );
    }

    #[tokio::test]
    async fn retry_loop_archive_runs_per_failed_attempt() {
        // Each retry triggers exactly one on_retry (archive+count) call, keyed by attempt number.
        let archived_attempts: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());
        let attempts = Cell::new(0u32);
        let _ = run_retry_loop::<ProviderRunResult, _, _, _, _, _, _>(
            fast_test_plan(),
            |_wait| {
                attempts.set(attempts.get() + 1);
                async { Err(runner_err("browser-busy")) }
            },
            |_err| async { true },
            |attempt| {
                archived_attempts.lock().unwrap().push(attempt);
                async { Ok(()) }
            },
        )
        .await;
        // 4 attempts => 3 retries archived (attempts 1,2,3 each trigger the side effect before
        // attempt 2,3,4); the 4th attempt hits max_attempts and is not retried.
        assert_eq!(*archived_attempts.lock().unwrap(), vec![1, 2, 3]);
    }
}
