// The lease/auth wire types now live in the shared `gate` crate (so the executor can MINT and
// the daemon can VERIFY the same format). These shims keep every existing `crate::auth::*` /
// `crate::lease::*` path in `core` (notably `core/src/api.rs`) compiling unchanged.
mod auth {
    pub use gate::auth::*;
}
mod lease {
    pub use gate::lease::*;
}

pub mod api;
pub mod archive_digest;
pub mod audit;
pub mod cancel;
pub mod config;
pub mod downloads;
pub mod nvidia;
pub mod provider;
pub mod queue;
pub mod reaper;
pub mod recovery;
pub mod registry;
pub mod retry;
pub mod session;
pub mod terminal;
pub mod workflow;

pub use api::{build_router, AppState};
pub use config::AppConfig;
pub use provider::{ProviderKind, ProviderRunRequest, ProviderRunResult};
pub use queue::{QueueLane, Scheduler};
pub use registry::Registry;
pub use session::{SessionRecord, SessionState, TaskOutcome};

pub type DispatchResult<T> = Result<T, DispatchError>;

#[derive(Debug, thiserror::Error)]
pub enum DispatchError {
    #[error("configuration error: {0}")]
    Config(#[from] config::ConfigError),
    #[error("registry error: {0}")]
    Registry(#[from] registry::RegistryError),
    #[error("provider error: {0}")]
    Provider(#[from] provider::ProviderError),
    #[error("task not found: {0}")]
    NotFound(String),
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("not implemented: {0}")]
    NotImplemented(String),
    #[error("workflow enforcement bootstrap failed: {0}")]
    WorkflowBootstrap(String),
}
