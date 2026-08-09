#![cfg_attr(windows, allow(clippy::result_large_err))]
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const DEFAULT_CONFIG_PATH: &str = "~/.webai-dispatch/config.toml";
const DEFAULT_DB_PATH: &str = "~/.webai-dispatch/webai-dispatch.sqlite3";
const DEFAULT_RUNTIME_DIR: &str = "~/.webai-dispatch/runs";
const DEFAULT_ARCHIVE_DIR: &str = "~/.webai-dispatch/archive";
const DEFAULT_DOWNLOADS_DIR: &str = "~/Downloads";
const DEFAULT_WORKFLOW_DIR: &str = "~/.webai-dispatch/workflow";
const DEFAULT_NVIDIA_MODELS_PATH: &str = "~/.webai-dispatch/nvidia-models.toml";
const DEFAULT_NVIDIA_ENV_PATH: &str = "~/.webai-dispatch/nvidia.env";
const DEFAULT_AUTH_TOKEN_PATH: &str = "~/.webai-dispatch/auth-token";
const DEFAULT_OPERATOR_TOKEN_PATH: &str = "~/.webai-dispatch/operator-token";
const DEFAULT_SERVICE_TOKEN_PATH: &str = "~/.webai-dispatch/service-token";
const DEFAULT_SIGNING_KEY_PATH: &str = "~/.webai-dispatch/lease-key";
const DEFAULT_CHATGPT_RUNNER_PATH: &str = "~/.webai-dispatch/bin/checkpoint_chatgpt.py";
const DEFAULT_GEMINI_SCRIPT_PATH: &str = "~/.webai-dispatch/bin/gemini_web.py";
// Flipped to "rust_ts" 2026-06-19 after live A/B: the TS runner drove a real
// ChatGPT Pro session end-to-end with a nonce-safe tab close. Python stays the
// reversible fallback (set "python" here or in config.toml to roll back). Gemini
// stays "python" because its TS path is not yet live-validated.
const DEFAULT_CHATGPT_ENGINE: &str = "rust_ts";
const DEFAULT_GEMINI_ENGINE: &str = "python";
const DEFAULT_NODE_PATH: &str = "node";
const DEFAULT_TS_RUNNER_SCRIPT: &str = "~/.webai-dispatch/bin/runner/src/cli.ts";
pub(crate) const DEFAULT_RUST_BOOTSTRAP_ZIP: &str =
    "rust-bootstrap/rust-toolchain-rustc-cargo-rustfmt-cargo-fmt-clippy-cargo-clippy-rustup-cargo-nextest-cargo-vendor-x86_64-linux-1.96.0.zip";
pub(crate) const DEFAULT_RUST_BOOTSTRAP_SCRIPT: &str = "rust-bootstrap/sandbox-rust-bootstrap.sh";

static SECRET_FILE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("failed to read config {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to read auth token {path}: {source}")]
    ReadAuthToken {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to read {kind} file {path}: {source}")]
    ReadSecretFile {
        kind: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to write {kind} file {path}: {source}")]
    WriteSecretFile {
        kind: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("invalid {kind} file {path}: {reason}")]
    InvalidSecretFile {
        kind: &'static str,
        path: PathBuf,
        reason: &'static str,
    },
    #[error("no path configured for {kind}")]
    MissingSecretFilePath { kind: &'static str },
    #[error("failed to parse config {path}: {source}")]
    Parse {
        path: PathBuf,
        source: toml::de::Error,
    },
    #[error("failed to create directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("invalid runner config: {message}")]
    InvalidRunnerConfig { message: String },
    #[error("invalid retention config: {message}")]
    InvalidRetentionConfig { message: String },
    #[error("invalid bind address {host}:{port}: {source}")]
    BindAddr {
        host: String,
        port: u16,
        source: std::net::AddrParseError,
    },
    #[error("could not determine home directory")]
    MissingHome,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
#[derive(Default)]
pub struct AppConfig {
    pub server: ServerConfig,
    pub storage: StorageConfig,
    pub limits: LimitsConfig,
    pub queue: QueueConfig,
    pub retention: RetentionConfig,
    pub providers: ProvidersConfig,
    pub runner: RunnerConfig,
    pub workflow: WorkflowConfig,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub auth_token_file: Option<PathBuf>,
    pub operator_token_file: Option<PathBuf>,
    pub service_token_file: Option<PathBuf>,
    pub signing_key_file: Option<PathBuf>,
    /// Explicit override. When absent, Core derives a TTL covering every managed attempt, retry
    /// delay, queue pacing interval, optional follow-up grace, and cleanup margin.
    #[serde(default)]
    pub task_capability_ttl_seconds: Option<u64>,
    pub require_auth_for_nonloopback: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 8765,
            auth_token_file: Some(PathBuf::from(DEFAULT_AUTH_TOKEN_PATH)),
            operator_token_file: Some(PathBuf::from(DEFAULT_OPERATOR_TOKEN_PATH)),
            service_token_file: Some(PathBuf::from(DEFAULT_SERVICE_TOKEN_PATH)),
            signing_key_file: Some(PathBuf::from(DEFAULT_SIGNING_KEY_PATH)),
            task_capability_ttl_seconds: None,
            require_auth_for_nonloopback: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct StorageConfig {
    pub db_path: PathBuf,
    pub runtime_dir: PathBuf,
    pub archive_dir: PathBuf,
    pub downloads_dir: PathBuf,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            db_path: PathBuf::from(DEFAULT_DB_PATH),
            runtime_dir: PathBuf::from(DEFAULT_RUNTIME_DIR),
            archive_dir: PathBuf::from(DEFAULT_ARCHIVE_DIR),
            downloads_dir: PathBuf::from(DEFAULT_DOWNLOADS_DIR),
        }
    }
}

/// Daemon-boundary implementation workflow gate. Review, overview, and ask bypass
/// this subsystem. When `enforce` is true, implement calls use an internally managed
/// one-shot workflow by default; an operator can disable auto-management per request
/// and provide an explicit bound lease. Honesty (D8): even when enforced, the lease key
/// is same-uid readable, so this closes anonymous + accidental bypass and provides
/// audit — it is NOT cryptographic non-mintability against a malicious same-uid actor.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct WorkflowConfig {
    pub enforce: bool,
    /// When enabled, an implement submission without an explicit lease gets an
    /// internal one-shot workflow. Callers can still opt out and provide a lease.
    pub auto_manage: bool,
    pub dir: PathBuf,
}

impl Default for WorkflowConfig {
    fn default() -> Self {
        Self {
            enforce: false,
            auto_manage: true,
            dir: PathBuf::from(DEFAULT_WORKFLOW_DIR),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct LimitsConfig {
    pub active_web: usize,
    pub active_nvidia: usize,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            active_web: 10,
            active_nvidia: 8,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct QueueConfig {
    /// Minimum interval between web-question starts while another question is queued or active.
    /// A lone question bypasses this delay.
    pub backlog_spacing_seconds: u64,
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self {
            backlog_spacing_seconds: 300,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct RetentionConfig {
    pub finished_keep: usize,
    pub finished_ttl_hours: u64,
    pub error_ttl_hours: u64,
    pub sweep_interval_seconds: u64,
    pub recovery_stale_minutes: u64,
    pub tab_reclaim_minutes: u64,
    pub tab_followup_grace_minutes: u64,
    /// Run CDP orphan-tab cleanup. Disable this for extension-only browser control.
    pub orphan_tab_sweep_enabled: bool,
    /// Rotate the metadata-only Core audit log before the next line would exceed this size.
    pub audit_log_max_bytes: u64,
    /// Number of immutable rotated Core audit files retained in addition to the live log.
    pub audit_log_keep_files: usize,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            finished_keep: 50,
            finished_ttl_hours: 48,
            error_ttl_hours: 168,
            sweep_interval_seconds: 300,
            recovery_stale_minutes: 30,
            tab_reclaim_minutes: 30,
            tab_followup_grace_minutes: 180,
            orphan_tab_sweep_enabled: true,
            audit_log_max_bytes: crate::audit::DEFAULT_AUDIT_LOG_MAX_BYTES,
            audit_log_keep_files: crate::audit::DEFAULT_AUDIT_LOG_KEEP_FILES,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct RunnerConfig {
    pub chatgpt_engine: String,
    pub gemini_engine: String,
    pub node_path: PathBuf,
    pub ts_runner_script: PathBuf,
    pub gate_bin: Option<PathBuf>,
}

impl Default for RunnerConfig {
    fn default() -> Self {
        Self {
            chatgpt_engine: DEFAULT_CHATGPT_ENGINE.to_string(),
            gemini_engine: DEFAULT_GEMINI_ENGINE.to_string(),
            node_path: PathBuf::from(DEFAULT_NODE_PATH),
            ts_runner_script: PathBuf::from(DEFAULT_TS_RUNNER_SCRIPT),
            gate_bin: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct ProvidersConfig {
    pub nvidia_models_path: PathBuf,
    pub nvidia_key_file: Option<PathBuf>,
    pub nvidia_env_path: PathBuf,
    pub nvidia_per_key_rpm: u32,
    pub nvidia_max_concurrency: u32,
    pub nvidia_retry_max_seconds: u64,
    pub nvidia_request_timeout_seconds: u64,
    pub agent_roots: Vec<PathBuf>,
    pub agent_max_tool_iterations: u32,
    pub chatgpt_runner_path: PathBuf,
    #[serde(skip)]
    pub runner: RunnerConfig,
    pub gemini_script_path: PathBuf,
    pub auto_rust_bootstrap: bool,
    pub rust_bootstrap_zip: Option<PathBuf>,
    pub rust_bootstrap_script: Option<PathBuf>,
    pub chatgpt_poll_seconds: u64,
    pub chatgpt_max_wait_minutes: u64,
    pub chatgpt_runner_think_stall_seconds: u64,
    pub chatgpt_runner_timeout_minutes: u64,
    pub chatgpt_runner_max_model_retries: u32,
    pub chatgpt_retry_min_seconds: u64,
    /// Global secret/key detection switch. Structural upload checks remain enabled when false.
    pub upload_secret_detection_enabled: bool,
    /// Exact owner-controlled browser profiles allowed to disable secret/key detection.
    pub secret_scan_exempt_browser_profiles: Vec<BrowserSecretScanProfile>,
    #[serde(alias = "comet_cdp_port")]
    pub browser_cdp_port: u16,
    pub browser_fallback_cdp_port: Option<u16>,
    pub browser_fallback_start_script: Option<PathBuf>,
}

impl Default for ProvidersConfig {
    fn default() -> Self {
        Self {
            nvidia_models_path: PathBuf::from(DEFAULT_NVIDIA_MODELS_PATH),
            nvidia_key_file: None,
            nvidia_env_path: PathBuf::from(DEFAULT_NVIDIA_ENV_PATH),
            nvidia_per_key_rpm: 40,
            nvidia_max_concurrency: 8,
            nvidia_retry_max_seconds: 120,
            nvidia_request_timeout_seconds: 600,
            agent_roots: Vec::new(),
            agent_max_tool_iterations: 8,
            chatgpt_runner_path: PathBuf::from(DEFAULT_CHATGPT_RUNNER_PATH),
            runner: RunnerConfig::default(),
            gemini_script_path: PathBuf::from(DEFAULT_GEMINI_SCRIPT_PATH),
            auto_rust_bootstrap: true,
            rust_bootstrap_zip: Some(PathBuf::from(DEFAULT_RUST_BOOTSTRAP_ZIP)),
            rust_bootstrap_script: Some(PathBuf::from(DEFAULT_RUST_BOOTSTRAP_SCRIPT)),
            chatgpt_poll_seconds: 5,
            chatgpt_max_wait_minutes: 155,
            chatgpt_runner_think_stall_seconds: 4500,
            chatgpt_runner_timeout_minutes: 150,
            chatgpt_runner_max_model_retries: 3,
            chatgpt_retry_min_seconds: 600,
            upload_secret_detection_enabled: true,
            secret_scan_exempt_browser_profiles: Vec::new(),
            browser_cdp_port: 9222,
            browser_fallback_cdp_port: None,
            browser_fallback_start_script: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BrowserSecretScanProfile {
    pub name: String,
    pub cdp_port: u16,
    pub app_path: PathBuf,
    pub user_data_dir: PathBuf,
}

impl AppConfig {
    pub fn load_from_env() -> Result<Self, ConfigError> {
        let path = env::var_os("WEBAI_DISPATCH_CONFIG")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG_PATH));
        Self::load(Some(path))
    }

    pub fn load(path: Option<PathBuf>) -> Result<Self, ConfigError> {
        let raw_path = path.unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG_PATH));
        let config_path = expand_path(&raw_path)?;
        let mut config = if config_path.exists() {
            let content = fs::read_to_string(&config_path).map_err(|source| ConfigError::Read {
                path: config_path.clone(),
                source,
            })?;
            toml::from_str::<AppConfig>(&content).map_err(|source| ConfigError::Parse {
                path: config_path.clone(),
                source,
            })?
        } else {
            AppConfig::default()
        };
        config.normalize_paths()?;
        config.validate_retention_config()?;
        Ok(config)
    }

    pub fn bind_addr(&self) -> Result<SocketAddr, ConfigError> {
        let raw = format!("{}:{}", self.server.host, self.server.port);
        raw.parse().map_err(|source| ConfigError::BindAddr {
            host: self.server.host.clone(),
            port: self.server.port,
            source,
        })
    }

    pub fn ensure_storage_dirs(&self) -> Result<(), ConfigError> {
        if let Some(parent) = self.storage.db_path.parent() {
            create_dir(parent)?;
        }
        create_dir(&self.storage.runtime_dir)?;
        create_dir(&self.storage.archive_dir)?;
        Ok(())
    }

    pub fn validate_runner_preflight(&self) -> Result<(), ConfigError> {
        validate_engine_preflight("chatgpt", &self.runner.chatgpt_engine, &self.runner)?;
        validate_engine_preflight("gemini", &self.runner.gemini_engine, &self.runner)?;
        Ok(())
    }

    pub fn validate_retention_config(&self) -> Result<(), ConfigError> {
        if self.retention.audit_log_max_bytes < crate::audit::MIN_AUDIT_LOG_MAX_BYTES {
            return Err(ConfigError::InvalidRetentionConfig {
                message: format!(
                    "retention.audit_log_max_bytes must be at least {}",
                    crate::audit::MIN_AUDIT_LOG_MAX_BYTES
                ),
            });
        }
        if !(1..=crate::audit::MAX_AUDIT_LOG_KEEP_FILES)
            .contains(&self.retention.audit_log_keep_files)
        {
            return Err(ConfigError::InvalidRetentionConfig {
                message: format!(
                    "retention.audit_log_keep_files must be between 1 and {}",
                    crate::audit::MAX_AUDIT_LOG_KEEP_FILES
                ),
            });
        }
        Ok(())
    }

    pub fn load_auth_token(&self) -> Result<Option<String>, ConfigError> {
        let Some(path) = &self.server.auth_token_file else {
            return Ok(None);
        };

        match fs::read_to_string(path) {
            Ok(contents) => {
                let token = contents.trim();
                if token.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(token.to_string()))
                }
            }
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(ConfigError::ReadAuthToken {
                path: path.clone(),
                source,
            }),
        }
    }

    pub fn load_operator_token(&self) -> Result<Option<String>, ConfigError> {
        if let Some(token) =
            load_optional_token_file(self.server.operator_token_file.as_deref(), "operator token")?
        {
            return Ok(Some(token));
        }

        // Migration path: an existing legacy auth token remains the operator
        // credential until a dedicated operator-token file is populated.
        self.load_auth_token()
    }

    pub fn load_or_create_service_token(&self) -> Result<String, ConfigError> {
        let _guard = SECRET_FILE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let path =
            required_secret_path(self.server.service_token_file.as_deref(), "service token")?;

        match read_service_token(&path)? {
            Some(token) => Ok(token),
            None => {
                let token = random_hex(32);
                if create_secret_file(&path, token.as_bytes(), "service token")? {
                    Ok(token)
                } else {
                    read_service_token(&path)?.ok_or(ConfigError::InvalidSecretFile {
                        kind: "service token",
                        path,
                        reason: "file disappeared during creation",
                    })
                }
            }
        }
    }

    pub fn load_or_create_signing_key(&self) -> Result<Vec<u8>, ConfigError> {
        let _guard = SECRET_FILE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let path =
            required_secret_path(self.server.signing_key_file.as_deref(), "lease signing key")?;

        match read_signing_key(&path)? {
            Some(key) => Ok(key),
            None => {
                let mut key = vec![0_u8; 32];
                let mut rng = OsRng;
                rng.fill_bytes(&mut key);

                // This 0600 file is still readable by another process running as
                // the same uid. The lease/capability MAC therefore raises the bar
                // and improves auditing, but it is not cryptographically
                // non-mintable against a same-uid actor; true non-mintability
                // requires a later human-gated issuer in a separate trust domain.
                if create_secret_file(&path, &key, "lease signing key")? {
                    Ok(key)
                } else {
                    read_signing_key(&path)?.ok_or(ConfigError::InvalidSecretFile {
                        kind: "lease signing key",
                        path,
                        reason: "file disappeared during creation",
                    })
                }
            }
        }
    }

    fn normalize_paths(&mut self) -> Result<(), ConfigError> {
        self.storage.db_path = expand_path(&self.storage.db_path)?;
        self.storage.runtime_dir = expand_path(&self.storage.runtime_dir)?;
        self.storage.archive_dir = expand_path(&self.storage.archive_dir)?;
        self.storage.downloads_dir = expand_path(&self.storage.downloads_dir)?;
        self.workflow.dir = expand_path(&self.workflow.dir)?;
        self.server.auth_token_file = self
            .server
            .auth_token_file
            .as_deref()
            .map(expand_path)
            .transpose()?;
        self.server.operator_token_file = self
            .server
            .operator_token_file
            .as_deref()
            .map(expand_path)
            .transpose()?;
        self.server.service_token_file = self
            .server
            .service_token_file
            .as_deref()
            .map(expand_path)
            .transpose()?;
        self.server.signing_key_file = self
            .server
            .signing_key_file
            .as_deref()
            .map(expand_path)
            .transpose()?;
        self.runner.node_path = expand_path(&self.runner.node_path)?;
        self.runner.ts_runner_script = expand_path(&self.runner.ts_runner_script)?;
        self.runner.gate_bin = self
            .runner
            .gate_bin
            .as_deref()
            .map(expand_path)
            .transpose()?;
        self.providers.nvidia_models_path = expand_path(&self.providers.nvidia_models_path)?;
        self.providers.nvidia_key_file = self
            .providers
            .nvidia_key_file
            .as_deref()
            .map(expand_path)
            .transpose()?;
        self.providers.nvidia_env_path = expand_path(&self.providers.nvidia_env_path)?;
        self.providers.agent_roots = self
            .providers
            .agent_roots
            .iter()
            .map(|path| expand_path(path))
            .collect::<Result<Vec<_>, _>>()?;
        self.providers.chatgpt_runner_path = expand_path(&self.providers.chatgpt_runner_path)?;
        self.providers.gemini_script_path = expand_path(&self.providers.gemini_script_path)?;
        self.providers.browser_fallback_start_script = self
            .providers
            .browser_fallback_start_script
            .as_deref()
            .map(expand_path)
            .transpose()?;
        for profile in &mut self.providers.secret_scan_exempt_browser_profiles {
            profile.app_path = expand_path(&profile.app_path)?;
            profile.user_data_dir = expand_path(&profile.user_data_dir)?;
        }
        self.providers.rust_bootstrap_zip = self
            .providers
            .rust_bootstrap_zip
            .as_deref()
            .map(expand_path)
            .transpose()?;
        self.providers.rust_bootstrap_script = self
            .providers
            .rust_bootstrap_script
            .as_deref()
            .map(expand_path)
            .transpose()?;
        self.providers.runner = self.runner.clone();
        Ok(())
    }
}

fn load_optional_token_file(
    path: Option<&Path>,
    kind: &'static str,
) -> Result<Option<String>, ConfigError> {
    let Some(path) = path.filter(|path| !path.as_os_str().is_empty()) else {
        return Ok(None);
    };
    let path = expand_path(path)?;

    match fs::read_to_string(&path) {
        Ok(contents) => {
            let token = contents.trim();
            if token.is_empty() {
                Ok(None)
            } else {
                Ok(Some(token.to_string()))
            }
        }
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(ConfigError::ReadSecretFile { kind, path, source }),
    }
}

fn required_secret_path(path: Option<&Path>, kind: &'static str) -> Result<PathBuf, ConfigError> {
    let Some(path) = path.filter(|path| !path.as_os_str().is_empty()) else {
        return Err(ConfigError::MissingSecretFilePath { kind });
    };
    expand_path(path)
}

fn read_service_token(path: &Path) -> Result<Option<String>, ConfigError> {
    match fs::read_to_string(path) {
        Ok(contents) => {
            let token = contents.trim();
            if token.is_empty() {
                Err(ConfigError::InvalidSecretFile {
                    kind: "service token",
                    path: path.to_path_buf(),
                    reason: "token is empty",
                })
            } else {
                Ok(Some(token.to_string()))
            }
        }
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(ConfigError::ReadSecretFile {
            kind: "service token",
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn read_signing_key(path: &Path) -> Result<Option<Vec<u8>>, ConfigError> {
    match fs::read(path) {
        Ok(key) if key.len() >= 32 => Ok(Some(key)),
        Ok(_) => Err(ConfigError::InvalidSecretFile {
            kind: "lease signing key",
            path: path.to_path_buf(),
            reason: "key must contain at least 32 bytes",
        }),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(ConfigError::ReadSecretFile {
            kind: "lease signing key",
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn create_secret_file(
    path: &Path,
    contents: &[u8],
    kind: &'static str,
) -> Result<bool, ConfigError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        create_dir(parent)?;
    }

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);

    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(source) if source.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        Err(source) => {
            return Err(ConfigError::WriteSecretFile {
                kind,
                path: path.to_path_buf(),
                source,
            })
        }
    };

    if let Err(source) = file.write_all(contents).and_then(|_| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(ConfigError::WriteSecretFile {
            kind,
            path: path.to_path_buf(),
            source,
        });
    }
    Ok(true)
}

fn random_hex(byte_len: usize) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut bytes = vec![0_u8; byte_len];
    let mut rng = OsRng;
    rng.fill_bytes(&mut bytes);

    let mut output = String::with_capacity(byte_len.saturating_mul(2));
    for byte in bytes {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    output
}

fn create_dir(path: &Path) -> Result<(), ConfigError> {
    fs::create_dir_all(path).map_err(|source| ConfigError::CreateDir {
        path: path.to_path_buf(),
        source,
    })
}

fn validate_engine_preflight(
    provider: &str,
    engine: &str,
    runner: &RunnerConfig,
) -> Result<(), ConfigError> {
    match engine.trim().to_ascii_lowercase().as_str() {
        "" | "python" => Ok(()),
        "rust_ts" => {
            require_program_available(provider, "runner.node_path", &runner.node_path)?;
            require_existing_file(
                provider,
                "runner.ts_runner_script",
                &runner.ts_runner_script,
            )?;
            match runner.gate_bin.as_deref() {
                Some(path) => require_existing_file(provider, "runner.gate_bin", path),
                None => require_program_available(provider, "webai-gate", Path::new("webai-gate")),
            }
        }
        other => Err(ConfigError::InvalidRunnerConfig {
            message: format!(
                "unsupported {provider}_engine {other:?}; expected \"python\" or \"rust_ts\""
            ),
        }),
    }
}

fn require_existing_file(provider: &str, label: &str, path: &Path) -> Result<(), ConfigError> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Ok(_) => Err(ConfigError::InvalidRunnerConfig {
            message: format!(
                "{provider} rust_ts requires {label} to be a file, got {}",
                path.display()
            ),
        }),
        Err(source) => Err(ConfigError::InvalidRunnerConfig {
            message: format!(
                "{provider} rust_ts requires {label} at {}: {source}",
                path.display()
            ),
        }),
    }
}

fn require_program_available(
    provider: &str,
    label: &str,
    program: &Path,
) -> Result<(), ConfigError> {
    if is_path_like(program) {
        return require_existing_file(provider, label, program);
    }

    if env::var_os("PATH")
        .map(|paths| {
            env::split_paths(&paths).any(|dir| {
                program_candidates(&dir, program)
                    .into_iter()
                    .any(|candidate| {
                        fs::metadata(candidate)
                            .map(|metadata| metadata.is_file())
                            .unwrap_or(false)
                    })
            })
        })
        .unwrap_or(false)
    {
        Ok(())
    } else {
        Err(ConfigError::InvalidRunnerConfig {
            message: format!(
                "{provider} rust_ts requires {label} program {:?} to be available on PATH",
                program
            ),
        })
    }
}

fn is_path_like(path: &Path) -> bool {
    path.is_absolute() || path.components().count() > 1
}

fn program_candidates(dir: &Path, program: &Path) -> Vec<PathBuf> {
    let base = dir.join(program);
    #[cfg(windows)]
    {
        if program.extension().is_some() {
            return vec![base];
        }
        let pathext = env::var_os("PATHEXT")
            .map(|value| {
                value
                    .to_string_lossy()
                    .split(';')
                    .filter_map(|ext| {
                        let ext = ext.trim();
                        (!ext.is_empty()).then(|| ext.to_string())
                    })
                    .collect::<Vec<_>>()
            })
            .filter(|items| !items.is_empty())
            .unwrap_or_else(|| {
                vec![
                    ".COM".to_string(),
                    ".EXE".to_string(),
                    ".BAT".to_string(),
                    ".CMD".to_string(),
                ]
            });
        let mut candidates = Vec::with_capacity(pathext.len() + 1);
        candidates.push(base);
        for ext in pathext {
            candidates.push(dir.join(format!("{}{}", program.display(), ext)));
        }
        candidates
    }
    #[cfg(not(windows))]
    {
        vec![base]
    }
}

pub fn default_config_path() -> Result<PathBuf, ConfigError> {
    expand_path(Path::new(DEFAULT_CONFIG_PATH))
}

pub fn expand_path(path: &Path) -> Result<PathBuf, ConfigError> {
    let raw = path.to_string_lossy();
    if raw == "~" {
        return Ok(home_dir()?.to_path_buf());
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return Ok(home_dir()?.join(rest));
    }
    Ok(path.to_path_buf())
}

pub fn home_dir() -> Result<PathBuf, ConfigError> {
    for key in ["HOME", "USERPROFILE"] {
        if let Some(path) = env::var_os(key)
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
        {
            return Ok(path);
        }
    }
    match (env::var_os("HOMEDRIVE"), env::var_os("HOMEPATH")) {
        (Some(drive), Some(path)) if !drive.is_empty() && !path.is_empty() => {
            let mut out = PathBuf::from(drive);
            out.push(path);
            Ok(out)
        }
        _ => Err(ConfigError::MissingHome),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_test_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_nanos();
        env::temp_dir().join(format!("webai-dispatch-config-test-{name}-{nanos}"))
    }

    #[test]
    fn server_auth_config_loads_and_normalizes() {
        let root = unique_test_path("auth-load");
        fs::create_dir_all(&root).expect("create temp config dir");
        let token_path = root.join("token.txt");
        let config_path = root.join("config.toml");
        fs::write(
            &config_path,
            format!(
                r#"
[server]
host = "127.0.0.1"
port = 9876
auth_token_file = {:?}
require_auth_for_nonloopback = false
"#,
                token_path.display().to_string()
            ),
        )
        .expect("write config");

        let config = AppConfig::load(Some(config_path)).expect("load config");
        assert_eq!(
            config.server.auth_token_file.as_deref(),
            Some(token_path.as_path())
        );
        assert!(!config.server.require_auth_for_nonloopback);
    }

    #[test]
    fn retention_tab_lifecycle_defaults_are_stable() {
        let config = AppConfig::default();
        assert_eq!(config.retention.tab_reclaim_minutes, 30);
        assert_eq!(config.retention.tab_followup_grace_minutes, 180);
        assert!(config.retention.orphan_tab_sweep_enabled);
        assert_eq!(config.retention.audit_log_max_bytes, 20 * 1024 * 1024);
        assert_eq!(config.retention.audit_log_keep_files, 5);
        assert_eq!(config.providers.browser_cdp_port, 9222);
        assert_eq!(config.providers.browser_fallback_cdp_port, None);
        assert_eq!(config.providers.browser_fallback_start_script, None);
    }

    #[test]
    fn audit_retention_config_is_loaded_and_bounded() {
        let root = unique_test_path("audit-retention");
        fs::create_dir_all(&root).expect("create temp config dir");
        let config_path = root.join("config.toml");
        fs::write(
            &config_path,
            "[retention]\naudit_log_max_bytes = 8192\naudit_log_keep_files = 3\n",
        )
        .expect("write config");
        let config = AppConfig::load(Some(config_path.clone())).expect("load audit retention");
        assert_eq!(config.retention.audit_log_max_bytes, 8192);
        assert_eq!(config.retention.audit_log_keep_files, 3);

        fs::write(
            &config_path,
            "[retention]\naudit_log_max_bytes = 4095\naudit_log_keep_files = 0\n",
        )
        .expect("write invalid config");
        let error = AppConfig::load(Some(config_path)).expect_err("reject unbounded audit config");
        assert!(error.to_string().contains("audit_log_max_bytes"));

        let mut config = AppConfig::default();
        config.retention.audit_log_keep_files = 0;
        let error = config
            .validate_retention_config()
            .expect_err("reject zero retained audit archives");
        assert!(error.to_string().contains("audit_log_keep_files"));
        config.retention.audit_log_keep_files = crate::audit::MAX_AUDIT_LOG_KEEP_FILES + 1;
        assert!(config.validate_retention_config().is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn legacy_comet_cdp_port_alias_still_loads() {
        let root = unique_test_path("legacy-comet-cdp-port");
        fs::create_dir_all(&root).expect("create temp config dir");
        let config_path = root.join("config.toml");
        fs::write(&config_path, "[providers]\ncomet_cdp_port = 9333\n").expect("write config");

        let config = AppConfig::load(Some(config_path)).expect("load legacy config alias");
        assert_eq!(config.providers.browser_cdp_port, 9333);
    }

    #[test]
    fn new_server_secret_paths_are_normalized() {
        let mut config = AppConfig::default();
        config.server.operator_token_file = Some(PathBuf::from("~/.tokens/operator"));
        config.server.service_token_file = Some(PathBuf::from("~/.tokens/service"));
        config.server.signing_key_file = Some(PathBuf::from("~/.tokens/signing"));

        config.normalize_paths().expect("normalize config paths");
        let home = home_dir().expect("home directory");
        assert_eq!(
            config.server.operator_token_file,
            Some(home.join(".tokens/operator"))
        );
        assert_eq!(
            config.server.service_token_file,
            Some(home.join(".tokens/service"))
        );
        assert_eq!(
            config.server.signing_key_file,
            Some(home.join(".tokens/signing"))
        );
    }

    #[test]
    fn runner_engine_defaults_after_ab_flip() {
        // chatgpt flipped to rust_ts after the 2026-06-19 live A/B; gemini stays python
        // (its TS path is not yet live-validated).
        let config = AppConfig::default();
        assert_eq!(config.runner.chatgpt_engine, "rust_ts");
        assert_eq!(config.runner.gemini_engine, "python");
        assert_eq!(config.providers.runner.gemini_engine, "python");
    }

    #[test]
    fn runner_preflight_skips_ts_paths_when_engines_are_python() {
        let mut config = AppConfig::default();
        config.runner.chatgpt_engine = "python".to_string();
        config.runner.gemini_engine = "python".to_string();
        config.runner.ts_runner_script = PathBuf::from("/missing/runner/src/cli.ts");
        config.runner.gate_bin = Some(PathBuf::from("/missing/webai-gate"));

        config
            .validate_runner_preflight()
            .expect("python engines do not require rust_ts runner paths");
    }

    #[test]
    fn runner_preflight_accepts_existing_rust_ts_paths() {
        let current_exe = env::current_exe().expect("current test executable path");
        let mut config = AppConfig::default();
        config.runner.chatgpt_engine = "rust_ts".to_string();
        config.runner.gemini_engine = "python".to_string();
        config.runner.node_path = current_exe.clone();
        config.runner.ts_runner_script = current_exe.clone();
        config.runner.gate_bin = Some(current_exe);

        config
            .validate_runner_preflight()
            .expect("existing rust_ts runner paths pass preflight");
    }

    #[test]
    fn runner_preflight_rejects_bare_node_not_on_path() {
        let current_exe = std::env::current_exe().expect("current test executable path");
        let mut config = AppConfig::default();
        config.runner.chatgpt_engine = "rust_ts".to_string();
        config.runner.gemini_engine = "python".to_string();
        config.runner.node_path = PathBuf::from("webai-nonexistent-node-xyz");
        config.runner.ts_runner_script = current_exe.clone();
        config.runner.gate_bin = Some(current_exe);
        let err = config
            .validate_runner_preflight()
            .expect_err("bare node not on PATH must fail preflight");
        let msg = err.to_string();
        assert!(msg.contains("runner.node_path"));
        assert!(msg.contains("available on PATH"));
    }

    #[test]
    fn runner_preflight_rejects_missing_rust_ts_script() {
        let current_exe = env::current_exe().expect("current test executable path");
        let mut config = AppConfig::default();
        config.runner.chatgpt_engine = "rust_ts".to_string();
        config.runner.gemini_engine = "python".to_string();
        config.runner.node_path = current_exe.clone();
        config.runner.ts_runner_script = unique_test_path("missing-runner").join("cli.ts");
        config.runner.gate_bin = Some(current_exe);

        let err = config
            .validate_runner_preflight()
            .expect_err("missing rust_ts script must fail preflight");
        assert!(err.to_string().contains("runner.ts_runner_script"));
    }

    #[test]
    fn auth_token_file_is_trimmed_and_missing_is_none() {
        let root = unique_test_path("auth-token");
        fs::create_dir_all(&root).expect("create temp token dir");
        let token_path = root.join("token.txt");
        fs::write(&token_path, "  abc123\n").expect("write token");

        let mut config = AppConfig::default();
        config.server.auth_token_file = Some(token_path.clone());
        assert_eq!(
            config.load_auth_token().expect("load token"),
            Some("abc123".to_string())
        );

        config.server.auth_token_file = Some(root.join("missing-token.txt"));
        assert_eq!(
            config.load_auth_token().expect("missing token is none"),
            None
        );
    }

    #[test]
    fn operator_token_prefers_dedicated_file_and_migrates_legacy_token() {
        let root = unique_test_path("operator-token");
        fs::create_dir_all(&root).expect("create temp token dir");
        let operator_path = root.join("operator-token");
        let legacy_path = root.join("auth-token");
        fs::write(&legacy_path, "  legacy-token\n").expect("write legacy token");

        let mut config = AppConfig::default();
        config.server.operator_token_file = Some(operator_path.clone());
        config.server.auth_token_file = Some(legacy_path);

        assert_eq!(
            config.load_operator_token().expect("load legacy fallback"),
            Some("legacy-token".to_string())
        );

        config.server.operator_token_file = None;
        assert_eq!(
            config
                .load_operator_token()
                .expect("load legacy fallback with no operator path"),
            Some("legacy-token".to_string())
        );

        config.server.operator_token_file = Some(PathBuf::new());
        assert_eq!(
            config
                .load_operator_token()
                .expect("load legacy fallback with empty operator path"),
            Some("legacy-token".to_string())
        );

        config.server.operator_token_file = Some(operator_path.clone());
        fs::write(&operator_path, "  \n").expect("write empty operator token");
        assert_eq!(
            config
                .load_operator_token()
                .expect("empty operator token falls back to legacy"),
            Some("legacy-token".to_string())
        );

        fs::write(&operator_path, "  operator-token\n").expect("write operator token");
        assert_eq!(
            config.load_operator_token().expect("load operator token"),
            Some("operator-token".to_string())
        );
    }

    #[test]
    fn operator_token_absence_does_not_generate_a_credential() {
        let root = unique_test_path("operator-token-absent");
        fs::create_dir_all(&root).expect("create temp token dir");

        let mut config = AppConfig::default();
        config.server.operator_token_file = Some(root.join("missing-operator-token"));
        config.server.auth_token_file = Some(root.join("missing-auth-token"));

        assert_eq!(
            config
                .load_operator_token()
                .expect("missing operator token"),
            None
        );
        assert!(!root.join("missing-operator-token").exists());
    }

    #[test]
    fn service_token_and_signing_keys_are_created_once() {
        let root = unique_test_path("generated-secrets");
        fs::create_dir_all(&root).expect("create temp secret dir");
        let service_path = root.join("service-token");
        let signing_path = root.join("lease-key");

        let mut config = AppConfig::default();
        config.server.service_token_file = Some(service_path.clone());
        config.server.signing_key_file = Some(signing_path.clone());

        let service_token = config
            .load_or_create_service_token()
            .expect("create service token");
        assert_eq!(service_token.len(), 64);
        assert!(service_token.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(
            config
                .load_or_create_service_token()
                .expect("reload service token"),
            service_token
        );

        let signing_key = config
            .load_or_create_signing_key()
            .expect("create signing key");
        assert_eq!(signing_key.len(), 32);
        assert_eq!(
            config
                .load_or_create_signing_key()
                .expect("reload signing key"),
            signing_key
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            assert_eq!(
                fs::metadata(service_path)
                    .expect("service token metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(signing_path)
                    .expect("signing key metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn short_existing_signing_key_is_rejected() {
        let root = unique_test_path("short-signing-key");
        fs::create_dir_all(&root).expect("create temp secret dir");
        let signing_path = root.join("lease-key");
        fs::write(&signing_path, [0_u8; 31]).expect("write short signing key");

        let mut config = AppConfig::default();
        config.server.signing_key_file = Some(signing_path);

        let err = config
            .load_or_create_signing_key()
            .expect_err("short signing key must fail");
        assert!(matches!(
            err,
            ConfigError::InvalidSecretFile {
                kind: "lease signing key",
                reason: "key must contain at least 32 bytes",
                ..
            }
        ));
    }

    #[test]
    fn annotated_config_template_parses_with_safe_public_defaults() {
        let config: AppConfig = toml::from_str(include_str!("../../config.example.toml")).unwrap();
        assert_eq!(config.limits.active_web, 10);
        assert_eq!(config.queue.backlog_spacing_seconds, 300);
        assert_eq!(config.providers.chatgpt_retry_min_seconds, 600);
        assert!(config
            .providers
            .secret_scan_exempt_browser_profiles
            .is_empty());
        assert!(config.providers.upload_secret_detection_enabled);
    }
}
