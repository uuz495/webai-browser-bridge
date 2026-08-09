//! Phase 0f — Gate C: terminal/recovery matrix (Pro projectreview3 finding #4 + #9).
//!
//! Two integration boundaries prove the same invariant — a non-success terminal task can NEVER
//! silently advance a workflow; recovery is explicit and operator-visible:
//!
//! - MACHINE boundary (`core::workflow`): `abandon_in_flight` recovers any wedged running phase (the success/error/cancel/timeout/missing-row/restart cases all funnel here once the in-flight task is dead), and only a matching SHIP stage review advances; a FIX-FIRST does not.
//! - HTTP boundary (disposable real core + operator auth): the operator verdict path requires terminal-DONE evidence. An error / cancelled / missing task — and a verdict with no task_id — is rejected (409/404/400), never a silent advance. The route is operator-only (401 without a bearer). This is the wired daemon surface, not an in-crate handler call.
//!
//! NOTE: `core::recovery` does NOT (yet) auto-reconcile a workflow against the task registry — that
//! daemon loop is Phase 1. Gate C locks the boundary contract those recovery primitives rely on.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use webai_dispatch_core::registry::NewSession;
use webai_dispatch_core::workflow::{
    Phase, Verdict, WorkflowMachine, WorkflowRegistry, WorkflowStore,
};
use webai_dispatch_core::{build_router, AppConfig, AppState, ProviderKind};

fn temp_dir(tag: &str) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let p = std::env::temp_dir().join(format!(
        "webai-0f-gatec-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

// ---- machine boundary --------------------------------------------------------------------------

fn machine(tag: &str) -> Arc<WorkflowMachine> {
    let store = Arc::new(WorkflowStore::open(temp_dir(tag)).unwrap());
    let reg = Arc::new(WorkflowRegistry::open(store).unwrap());
    reg.activate("wf-c", "plan-c", "base-c", 1).unwrap()
}

fn approve(m: &WorkflowMachine) {
    m.record_plan_review(Verdict::Ship, "review").unwrap();
    m.record_preexec_overview(Verdict::Ship, "overview")
        .unwrap();
    m.record_human_approval("exit-plan-mode").unwrap();
}

#[test]
fn abandon_in_flight_recovers_a_wedged_running_phase() {
    // A wedged plan-review (terminal-error / missing / timed-out task) recovers to Draft.
    let m = machine("abandon-pr");
    m.begin_plan_review("pr-task").unwrap();
    assert!(matches!(
        m.snapshot().phase,
        Phase::PlanReviewRunning { .. }
    ));
    m.abandon_in_flight("plan-review task errored/timed out")
        .unwrap();
    assert_eq!(
        m.snapshot().phase,
        Phase::Draft,
        "abandon must recover a wedged plan-review, not leave it stuck"
    );

    // A wedged stage implementation recovers to StageReady{1} (ready for a fresh attempt).
    let m = machine("abandon-impl");
    approve(&m);
    let base = m.snapshot().baseline_commit.clone();
    m.begin_stage_impl(1, "impl-task", &base, true, "plan-c")
        .unwrap();
    assert!(matches!(m.snapshot().phase, Phase::StageImplRunning { .. }));
    m.abandon_in_flight("impl task missing from registry")
        .unwrap();
    assert!(
        matches!(m.snapshot().phase, Phase::StageReady { stage_id: 1 }),
        "abandon must recover a wedged stage impl to StageReady, got {:?}",
        m.snapshot().phase
    );
}

#[test]
fn only_a_matching_ship_terminal_advances_the_workflow() {
    // A non-success (FIX-FIRST) review must NOT advance — it returns to StageReady for a retry.
    let m = machine("fixfirst");
    approve(&m);
    let base = m.snapshot().baseline_commit.clone();
    m.begin_stage_impl(1, "impl-1", &base, true, "plan-c")
        .unwrap();
    m.begin_stage_review(
        1, "impl-1", "commit-x", "commit-x", true, "plan-c", "review-1",
    )
    .unwrap();
    m.record_stage_review(Verdict::FixFirst).unwrap();
    assert!(
        matches!(m.snapshot().phase, Phase::StageReady { stage_id: 1 }),
        "a non-ship review must not advance the workflow (no silent advance), got {:?}",
        m.snapshot().phase
    );

    // Only a matching SHIP terminal advances the single-stage workflow to ReadyForPostexec.
    let m = machine("ship");
    approve(&m);
    let base = m.snapshot().baseline_commit.clone();
    m.begin_stage_impl(1, "impl-1", &base, true, "plan-c")
        .unwrap();
    m.begin_stage_review(
        1, "impl-1", "commit-x", "commit-x", true, "plan-c", "review-1",
    )
    .unwrap();
    m.record_stage_review(Verdict::Ship).unwrap();
    assert_eq!(
        m.snapshot().phase,
        Phase::ReadyForPostexec,
        "a ship review advances the single-stage workflow"
    );
}

// ---- HTTP boundary (disposable real core, operator auth) ----------------------------------------

fn enforce_config(workflow_id: &str) -> AppConfig {
    let root = temp_dir("core");
    let mut config = AppConfig::default();
    config.storage.db_path = root.join("webai.sqlite3");
    config.storage.runtime_dir = root.join("runs");
    config.storage.archive_dir = root.join("archive");
    config.storage.downloads_dir = root.join("downloads");
    config.providers.nvidia_models_path = root.join("nvidia-models.toml");
    config.providers.nvidia_env_path = root.join("nvidia.env");
    config.providers.chatgpt_runner_path = root.join("checkpoint_chatgpt.py");
    config.providers.gemini_script_path = root.join("gemini_web.py");
    // Keep bootstrap independent of a local rust_ts runner/gate install.
    config.runner.chatgpt_engine = "python".to_string();
    config.runner.gemini_engine = "python".to_string();
    config.providers.runner = config.runner.clone();
    config.server.auth_token_file = Some(root.join("auth-token"));
    config.server.operator_token_file = Some(root.join("operator-token"));
    config.server.service_token_file = Some(root.join("service-token"));
    config.server.signing_key_file = Some(root.join("lease-key"));
    // Migrated to the operator credential by bootstrap -> operator bearer == "op".
    std::fs::write(config.server.auth_token_file.as_ref().unwrap(), "op\n").unwrap();

    // Pre-create the workflow on disk so the bootstrap registry resolves it by id.
    let wf_dir = root.join("workflow");
    {
        let store = Arc::new(WorkflowStore::open(wf_dir.clone()).unwrap());
        WorkflowMachine::open_or_create(store, workflow_id, "plan-c", "base-c", 1).unwrap();
    }
    config.workflow.enforce = true;
    config.workflow.dir = wf_dir;
    config
}

struct EnforceCore {
    base: String,
    state: AppState,
    client: reqwest::Client,
    handle: tokio::task::JoinHandle<()>,
}

impl EnforceCore {
    fn create_task(&self, id: &str) {
        self.state
            .registry
            .create_session_with_id(
                id.to_string(),
                NewSession {
                    provider: ProviderKind::Nvidia,
                    model_alias: None,
                    prompt: "evidence".to_string(),
                    attachments: vec![],
                    one_shot: true,
                    expects_followup: false,
                    parent_task_id: None,
                },
            )
            .unwrap();
    }
    fn create_error_task(&self, id: &str) {
        self.create_task(id);
        self.state.registry.mark_running(id).unwrap();
        self.state
            .registry
            .mark_error(id, "boom", "evidence task failed".to_string())
            .unwrap();
    }
    fn create_cancelled_task(&self, id: &str) {
        self.create_task(id);
        self.state.registry.request_cancel(id).unwrap();
        self.state.registry.mark_cancelled(id).unwrap();
    }
    async fn advance(&self, body: serde_json::Value, bearer: Option<&str>) -> u16 {
        let mut req = self
            .client
            .post(format!("{}/v1/workflow/advance", self.base))
            .json(&body);
        if let Some(b) = bearer {
            req = req.header("authorization", format!("Bearer {b}"));
        }
        req.send().await.unwrap().status().as_u16()
    }
}

async fn spawn_enforce_core(workflow_id: &str) -> EnforceCore {
    let state = AppState::bootstrap(enforce_config(workflow_id)).expect("bootstrap enforce core");
    let state_for_registry = state.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = build_router(state).into_make_service_with_connect_info::<SocketAddr>();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let base = format!("http://{addr}");
    let client = reqwest::Client::new();
    for _ in 0..200 {
        if client.get(format!("{base}/healthz")).send().await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    EnforceCore {
        base,
        state: state_for_registry,
        client,
        handle,
    }
}

#[tokio::test]
async fn operator_verdict_path_rejects_non_terminal_done_evidence_over_http() {
    let core = spawn_enforce_core("wf-c-http").await;
    core.create_error_task("ev-error");
    core.create_cancelled_task("ev-cancel");

    let plan_review = |task: Option<&str>| {
        let mut b = json!({
            "command": "plan_review",
            "workflow_id": "wf-c-http",
            "verdict": "ship",
            "source": "op",
        });
        if let Some(t) = task {
            b["task_id"] = json!(t);
        }
        b
    };

    // An error-state task is not terminal-Done evidence -> 409 CONFLICT, no advance.
    assert_eq!(
        core.advance(plan_review(Some("ev-error")), Some("op"))
            .await,
        409,
        "an error-state task must be rejected as verdict evidence"
    );
    // A cancelled task (Error row, kind "cancelled") -> 409.
    assert_eq!(
        core.advance(plan_review(Some("ev-cancel")), Some("op"))
            .await,
        409,
        "a cancelled task must be rejected as verdict evidence"
    );
    // A missing task -> 404 NOT_FOUND, never a silent advance.
    assert_eq!(
        core.advance(plan_review(Some("ev-missing")), Some("op"))
            .await,
        404,
        "a missing task must be rejected as verdict evidence"
    );
    // No task_id -> 400: the taskless fallback is gone (a wedged workflow is reset via abandon).
    assert_eq!(
        core.advance(plan_review(None), Some("op")).await,
        400,
        "a verdict with no task_id must be rejected (no taskless advance)"
    );
    // The operator route is operator-only: no bearer -> 401.
    assert_eq!(
        core.advance(plan_review(Some("ev-error")), None).await,
        401,
        "the workflow advance route must require operator auth"
    );

    core.handle.abort();
}
