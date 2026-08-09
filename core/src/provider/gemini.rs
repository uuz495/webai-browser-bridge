use super::chatgpt::poll_out_dir_until_terminal;
use super::{Provider, ProviderError, ProviderKind, ProviderRunRequest, ProviderRunResult};
use crate::config::{ProvidersConfig, RunnerConfig};
use crate::session::SessionRecord;
use async_trait::async_trait;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;
use tracing::warn;

const DEFAULT_GEMINI_URL: &str = "https://gemini.google.com/app";
const DEFAULT_CLOSE_DELAY_SECONDS: u64 = 3600;
const DEFAULT_CDP_PORT: u16 = 9222;
const DEFAULT_POLL_SECONDS: u64 = 5;
const DEFAULT_MAX_WAIT_MINUTES: u64 = 155;
const DEFAULT_RUNNER_TIMEOUT_MINUTES: u64 = 150;

#[derive(Debug, Clone)]
pub struct GeminiProvider {
    script_path: PathBuf,
    runtime_dir: PathBuf,
    poll_interval: Duration,
    max_wait: Duration,
    runner_timeout_minutes: u64,
    cdp_port: u16,
    gemini_engine: String,
    node_path: PathBuf,
    ts_runner_script: PathBuf,
    gate_bin: Option<PathBuf>,
}

impl GeminiProvider {
    pub fn new(script_path: PathBuf) -> Self {
        Self::new_with_runtime(
            script_path,
            PathBuf::from("."),
            Duration::from_secs(DEFAULT_POLL_SECONDS),
            Duration::from_secs(DEFAULT_MAX_WAIT_MINUTES.saturating_mul(60)),
            DEFAULT_RUNNER_TIMEOUT_MINUTES,
            DEFAULT_CDP_PORT,
        )
    }

    pub fn new_with_runtime(
        script_path: PathBuf,
        runtime_dir: PathBuf,
        poll_interval: Duration,
        max_wait: Duration,
        runner_timeout_minutes: u64,
        cdp_port: u16,
    ) -> Self {
        let runner = RunnerConfig::default();
        Self {
            script_path,
            runtime_dir,
            poll_interval,
            max_wait,
            runner_timeout_minutes,
            cdp_port,
            gemini_engine: runner.gemini_engine,
            node_path: runner.node_path,
            ts_runner_script: runner.ts_runner_script,
            gate_bin: runner.gate_bin,
        }
    }

    pub fn from_provider_config(runtime_dir: PathBuf, providers: &ProvidersConfig) -> Self {
        // .max(1) guards mirror the historical ProviderSet construction (see the
        // matching note in ChatGptProvider::from_provider_config): a 0 poll interval
        // would busy-loop the status poller.
        Self::new_with_runtime(
            providers.gemini_script_path.clone(),
            runtime_dir,
            Duration::from_secs(providers.chatgpt_poll_seconds.max(1)),
            Duration::from_secs(providers.chatgpt_max_wait_minutes.max(1).saturating_mul(60)),
            providers.chatgpt_runner_timeout_minutes.max(1),
            providers.browser_cdp_port,
        )
        .with_runner_config(providers.runner.clone())
    }

    pub fn with_runner_config(mut self, runner: RunnerConfig) -> Self {
        self.gemini_engine = runner.gemini_engine;
        self.node_path = runner.node_path;
        self.ts_runner_script = runner.ts_runner_script;
        self.gate_bin = runner.gate_bin;
        self
    }

    pub fn script_path(&self) -> &PathBuf {
        &self.script_path
    }

    pub fn runtime_dir(&self) -> &PathBuf {
        &self.runtime_dir
    }

    pub fn gemini_engine(&self) -> &str {
        &self.gemini_engine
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

    async fn run_python_engine(
        &self,
        _request: ProviderRunRequest,
        _out_dir: &Path,
    ) -> Result<ProviderRunResult, ProviderError> {
        Err(ProviderError::NotImplemented(
            "gemini_engine=\"python\" remains the safe legacy/default stub; set [runner].gemini_engine=\"rust_ts\" to use the TypeScript CDP Gemini runner",
        ))
    }

    async fn run_rust_ts_engine(
        &self,
        request: ProviderRunRequest,
        out_dir: &Path,
    ) -> Result<ProviderRunResult, ProviderError> {
        let task_json = out_dir.join("task.json");
        write_gemini_ts_task_json(
            &task_json,
            &request,
            self.runner_timeout_minutes,
            self.cdp_port,
            self.gate_bin.as_deref(),
        )
        .await?;
        let start = spawn_gemini_ts_runner_background(
            &self.node_path,
            &self.ts_runner_script,
            &task_json,
            out_dir,
        )
        .await?;
        warn_if_start_out_dir_mismatch(&start, out_dir);
        poll_out_dir_until_terminal(
            out_dir,
            self.poll_interval,
            self.max_wait,
            request.expected_result,
        )
        .await
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GeminiEngine {
    Python,
    RustTs,
}

fn parse_gemini_engine(value: &str) -> Result<GeminiEngine, ProviderError> {
    match value.trim().to_ascii_lowercase().as_str() {
        "" | "python" => Ok(GeminiEngine::Python),
        "rust_ts" => Ok(GeminiEngine::RustTs),
        other => Err(ProviderError::RunnerError {
            kind: "invalid-runner-engine".to_string(),
            message: format!(
                "unsupported gemini_engine {other:?}; expected \"python\" or \"rust_ts\""
            ),
        }),
    }
}

#[async_trait]
impl Provider for GeminiProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Gemini
    }

    async fn run(
        &self,
        session: &SessionRecord,
        request: ProviderRunRequest,
    ) -> Result<ProviderRunResult, ProviderError> {
        let out_dir = self.out_dir_for(session);
        tokio::fs::create_dir_all(&out_dir).await?;
        match parse_gemini_engine(&self.gemini_engine)? {
            GeminiEngine::Python => self.run_python_engine(request, &out_dir).await,
            GeminiEngine::RustTs => self.run_rust_ts_engine(request, &out_dir).await,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeminiRunnerSpawnCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub runner_label: String,
}

#[derive(Debug, Clone, Deserialize)]
struct GeminiRunnerStartReport {
    // `pid`/`status` are not consumed by the daemon, but we deserialize them with their original types
    // so serde VALIDATES the runner's start-report schema: a malformed `pid` (e.g. "not-a-number") or
    // `status` makes the report fail to parse, the historical behavior. Read in `note_validated_fields`
    // so the contract is preserved without a dead_code allow (review fix — removing them silently
    // accepted malformed runner output).
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default)]
    out_dir: Option<String>,
    #[serde(default)]
    status: Option<String>,
}

impl GeminiRunnerStartReport {
    /// Read the validate-only fields so rustc/clippy treat them as used (derived `Debug` does NOT
    /// count). No runtime effect; preserves the serde schema-validation contract above.
    fn note_validated_fields(&self) {
        let _ = (&self.pid, &self.status);
    }
}

async fn write_gemini_ts_task_json(
    task_json: &Path,
    request: &ProviderRunRequest,
    timeout_minutes: u64,
    cdp_port: u16,
    gate_bin: Option<&Path>,
) -> Result<(), ProviderError> {
    let task = serde_json::json!({
        "provider": "gemini",
        "prompt": &request.prompt,
        "model": &request.model,
        "result_role": request.expected_result.result_role,
        "activity_requirement": request.expected_result.activity_requirement,
        "attachments": &request.attachments,
        "timeout_minutes": timeout_minutes,
        "url": DEFAULT_GEMINI_URL,
        "cdp_port": cdp_port,
        "close_delay_seconds": DEFAULT_CLOSE_DELAY_SECONDS,
        "keep_open": false,
        "gate_bin": gate_bin.map(|p| p.to_string_lossy().to_string()),
    });
    let mut raw = serde_json::to_vec_pretty(&task)?;
    raw.push(b'\n');
    tokio::fs::write(task_json, raw).await?;
    Ok(())
}

async fn spawn_gemini_ts_runner_background(
    node_path: &Path,
    ts_runner_script: &Path,
    task_json: &Path,
    out_dir: &Path,
) -> Result<GeminiRunnerStartReport, ProviderError> {
    let command =
        assemble_gemini_ts_runner_command(node_path, ts_runner_script, task_json, out_dir);
    spawn_assembled_gemini_runner_background(command).await
}

pub fn assemble_gemini_ts_runner_command(
    node_path: &Path,
    ts_runner_script: &Path,
    task_json: &Path,
    out_dir: &Path,
) -> GeminiRunnerSpawnCommand {
    GeminiRunnerSpawnCommand {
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

async fn spawn_assembled_gemini_runner_background(
    assembled: GeminiRunnerSpawnCommand,
) -> Result<GeminiRunnerStartReport, ProviderError> {
    let mut command = Command::new(&assembled.program);
    command.args(&assembled.args);

    let output = command.output().await?;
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

fn warn_if_start_out_dir_mismatch(start: &GeminiRunnerStartReport, out_dir: &Path) {
    if let Some(start_out_dir) = start.out_dir.as_deref() {
        if Path::new(start_out_dir) != out_dir {
            warn!(
                reported = %start_out_dir,
                expected = %out_dir.display(),
                "gemini runner reported a different out_dir than the dispatcher expected"
            );
        }
    }
}

fn parse_start_report(stdout: &str) -> Result<GeminiRunnerStartReport, serde_json::Error> {
    if let Ok(report) = serde_json::from_str::<GeminiRunnerStartReport>(stdout) {
        report.note_validated_fields();
        return Ok(report);
    }
    let start = stdout.find('{').unwrap_or(0);
    let end = stdout.rfind('}').map(|idx| idx + 1).unwrap_or(stdout.len());
    let report = serde_json::from_str::<GeminiRunnerStartReport>(&stdout[start..end])?;
    report.note_validated_fields();
    Ok(report)
}

fn path_arg(path: &Path) -> String {
    path.to_string_lossy().to_string()
}

#[cfg(test)]
mod tests {
    use super::{
        assemble_gemini_ts_runner_command, parse_gemini_engine, GeminiEngine, GeminiProvider,
    };
    use crate::config::ProvidersConfig;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    #[test]
    fn gemini_engine_parser_accepts_python_default_and_rust_ts() {
        assert_eq!(
            parse_gemini_engine("").expect("empty engine"),
            GeminiEngine::Python
        );
        assert_eq!(
            parse_gemini_engine("python").expect("python engine"),
            GeminiEngine::Python
        );
        assert_eq!(
            parse_gemini_engine("rust_ts").expect("rust_ts engine"),
            GeminiEngine::RustTs
        );
        assert!(parse_gemini_engine("other").is_err());
    }

    #[test]
    fn from_provider_config_clamps_zero_poll_wait_and_timeout() {
        let providers = ProvidersConfig {
            chatgpt_poll_seconds: 0,
            chatgpt_max_wait_minutes: 0,
            chatgpt_runner_timeout_minutes: 0,
            ..ProvidersConfig::default()
        };

        let provider = GeminiProvider::from_provider_config(PathBuf::from("/runs"), &providers);

        assert_eq!(provider.poll_interval, Duration::from_secs(1));
        assert_eq!(provider.max_wait, Duration::from_secs(60));
        assert_eq!(provider.runner_timeout_minutes, 1);
    }

    #[test]
    fn gemini_ts_runner_spawn_command_assembly_supports_rust_ts_engine() {
        let command = assemble_gemini_ts_runner_command(
            Path::new("/usr/local/bin/node"),
            Path::new("/repo/runner/src/cli.ts"),
            Path::new("/runs/g1/task.json"),
            Path::new("/runs/g1"),
        );

        assert_eq!(command.program, PathBuf::from("/usr/local/bin/node"));
        assert_eq!(
            command.args,
            vec![
                "--experimental-strip-types",
                "/repo/runner/src/cli.ts",
                "run",
                "--task-json",
                "/runs/g1/task.json",
                "--out-dir",
                "/runs/g1",
                "--background",
            ]
        );
        assert_eq!(command.runner_label, "/repo/runner/src/cli.ts");
    }
}
