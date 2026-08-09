use crate::session::{ExpectedResultContract, SessionRecord};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

pub mod chatgpt;
pub mod gemini;
pub mod nvidia;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Chatgpt,
    Nvidia,
    Gemini,
}

impl ProviderKind {
    pub fn is_web(self) -> bool {
        matches!(self, Self::Chatgpt | Self::Gemini)
    }
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = match self {
            Self::Chatgpt => "chatgpt",
            Self::Nvidia => "nvidia",
            Self::Gemini => "gemini",
        };
        f.write_str(value)
    }
}

impl FromStr for ProviderKind {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "chatgpt" | "chat_gpt" => Ok(Self::Chatgpt),
            "nvidia" => Ok(Self::Nvidia),
            "gemini" => Ok(Self::Gemini),
            other => Err(format!("unknown provider: {other}")),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProviderRunRequest {
    pub prompt: String,
    pub model: Option<String>,
    pub attachments: Vec<String>,
    pub intent: Option<String>,
    pub chatgpt_project: Option<String>,
    /// Persisted explicit Developer Mode App requirement. Prompt text is not authoritative.
    pub required_app: Option<String>,
    /// Immutable daemon-owned result contract loaded from SQLite for this task. Web runners may
    /// report evidence, but cannot select which result role or Activity proof the task accepts.
    pub expected_result: ExpectedResultContract,
    /// Open a legacy temporary ChatGPT conversation when true. The default GitHub handoff path uses
    /// persistent conversations so the resulting URL can be reused for follow-up.
    pub temporary: bool,
}

impl ProviderRunRequest {
    pub fn intent_or_implement(&self) -> &str {
        self.intent.as_deref().unwrap_or("implement")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderRunResult {
    pub model_id: Option<String>,
    pub text: String,
    pub out_dir: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("provider {0} is not implemented yet")]
    NotImplemented(&'static str),
    #[error("model config error: {0}")]
    ModelConfig(String),
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("NVIDIA upstream returned HTTP {status}: {body}")]
    RouterStatus { status: u16, body: String },
    #[error("OpenAI response did not contain choices[0].message.content")]
    MissingText,
    #[error("agent error: {0}")]
    Agent(String),
    #[error("invalid attachment {path}: {reason}")]
    InvalidAttachment { path: String, reason: String },
    #[error(
        "runner launch failed for {runner}: status={status:?}, stdout={stdout}, stderr={stderr}"
    )]
    RunnerLaunch {
        runner: String,
        status: Option<i32>,
        stdout: String,
        stderr: String,
    },
    /// A runner LAUNCH (the wrapper that spawns the detached browser runner) did not return its
    /// start report within the bounded launch budget. This is AMBIGUOUS: the wrapper may already
    /// have spawned a browser/owned a tab before it hung, so we MUST treat it as a non-retryable
    /// terminal outcome here — re-driving could put a second live browser on the same account.
    /// A later stage may only retry a launch timeout if a separate contract proves submitted=false
    /// AND there is no owned tab / active generation. The daemon-side bounded op SIGTERMs the hung
    /// wrapper child (kill_on_drop also fires) before surfacing this.
    #[error(
        "runner launch for {runner} timed out after {budget_seconds}s (ambiguous: a browser may already be live); not retryable here"
    )]
    RunnerLaunchTimeout { runner: String, budget_seconds: u64 },
    #[error("runner error {kind}: {message}")]
    RunnerError { kind: String, message: String },
    /// The runner completed one real submission but rejected its model provenance. The daemon must
    /// release the lane and re-queue at `not_before`; this is deliberately not a terminal error.
    #[error("runner deferred model attempt {next_model_attempt} until {not_before}: {reason}")]
    Deferred {
        not_before: String,
        retry_mode: String,
        next_model_attempt: u32,
        reason: String,
    },
    #[error("runner timed out after {max_wait_seconds}s; out_dir={out_dir:?}")]
    RunnerTimeout {
        max_wait_seconds: u64,
        out_dir: PathBuf,
    },
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("toml parse error: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

#[async_trait]
pub trait Provider: Send + Sync {
    fn kind(&self) -> ProviderKind;

    async fn run(
        &self,
        session: &SessionRecord,
        request: ProviderRunRequest,
    ) -> Result<ProviderRunResult, ProviderError>;
}
