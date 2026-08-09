//! Phase 0f — Gate A (core enforcement side): gateway↔core auth/cap contract (finding #1 + #9).
//!
//! Drives a DISPOSABLE real core (`build_router(AppState::bootstrap(..))`) over HTTP and proves the
//! daemon is the enforcement authority that makes the gateway's no-forward discipline sound:
//!
//! - anonymous submit → 401, and a FOREIGN client bearer → 401 (only the daemon's own service/operator token authenticates);
//! - spoofed `X-Forwarded-For` / `Forwarded` / `X-Real-IP` headers grant NOTHING (the core-side complement to the gateway stripping them);
//! - a per-task result call with no capability → 401, and a forged capability → 401.
//!
//! `/healthz` (public) returning 200 is the liveness control, so the 401s are auth-specific.
//!
//! The gateway side of this contract (it never forwards client identity, uses its own service
//! bearer + per-task cap) is locked separately in `gateway/tests/gate_a_gateway_core_contract.rs`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use gate::auth::wire::HEADER_TASK_CAPABILITY;
use gate::lease::TaskCapability;
use webai_dispatch_core::{build_router, AppConfig, AppState};

/// Pre-seeded secrets so the test KNOWS the daemon's own service token + signing key (bootstrap
/// loads these existing files instead of generating random ones), enabling the positive-auth path:
/// a valid service token is ACCEPTED and a valid capability ALLOWS /result — proving the gate is
/// not "reject everything" (review fix: Gate A core was rejection-only).
const SERVICE_TOKEN: &str = "phase0f-core-service-token-known";
const SIGNING_KEY: [u8; 32] = [0x5au8; 32];

fn temp_dir(tag: &str) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let p = std::env::temp_dir().join(format!(
        "webai-0f-gatea-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn disposable_config() -> AppConfig {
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
    config.runner.chatgpt_engine = "python".to_string();
    config.runner.gemini_engine = "python".to_string();
    config.providers.runner = config.runner.clone();
    config.server.auth_token_file = Some(root.join("auth-token"));
    config.server.operator_token_file = Some(root.join("operator-token"));
    config.server.service_token_file = Some(root.join("service-token"));
    config.server.signing_key_file = Some(root.join("lease-key"));
    // Pre-seed the known service token + signing key so bootstrap loads (not generates) them.
    std::fs::write(
        config.server.service_token_file.as_ref().unwrap(),
        format!("{SERVICE_TOKEN}\n"),
    )
    .unwrap();
    std::fs::write(
        config.server.signing_key_file.as_ref().unwrap(),
        SIGNING_KEY,
    )
    .unwrap();
    config
}

async fn spawn_core() -> (String, reqwest::Client, tokio::task::JoinHandle<()>) {
    let state = AppState::bootstrap(disposable_config()).expect("bootstrap disposable core");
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
    (base, client, handle)
}

#[tokio::test]
async fn core_enforces_service_auth_on_submit_and_capability_on_result() {
    let (base, c, handle) = spawn_core().await;
    let body = serde_json::json!({
        "provider": "nvidia",
        "model": "kimi",
        "prompt": "hi",
        "intent": "implement",
    });

    // Liveness control: the PUBLIC readiness route is reachable, so the 401s below are auth-specific.
    let health = c.get(format!("{base}/healthz")).send().await.unwrap();
    assert!(
        health.status().is_success(),
        "/healthz must be public + healthy, got {}",
        health.status()
    );

    // Anonymous submit -> 401.
    let r = c
        .post(format!("{base}/v1/tasks"))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.status().as_u16(),
        401,
        "anonymous POST /v1/tasks must be 401"
    );

    // A foreign client bearer -> 401 (the daemon accepts only its own service/operator token).
    let r = c
        .post(format!("{base}/v1/tasks"))
        .header("authorization", "Bearer client-stolen-token")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.status().as_u16(),
        401,
        "a foreign bearer must not authenticate to core"
    );

    // Spoofed forwarded/client-identity headers grant NOTHING (complements the gateway strip).
    let r = c
        .post(format!("{base}/v1/tasks"))
        .header("x-forwarded-for", "10.0.0.9")
        .header("forwarded", "for=10.0.0.9;host=evil.example")
        .header("x-real-ip", "10.0.0.9")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.status().as_u16(),
        401,
        "forwarded identity headers must not bypass core auth"
    );

    // Per-task result WITHOUT a capability -> 401.
    let r = c
        .get(format!("{base}/v1/tasks/some-task/result"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.status().as_u16(),
        401,
        "a per-task result call with no capability must be 401"
    );

    // A forged capability -> 401 (never silently accepted).
    let r = c
        .get(format!("{base}/v1/tasks/some-task/result"))
        .header(HEADER_TASK_CAPABILITY, "not-a-real-capability")
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.status().as_u16(),
        401,
        "a forged task capability must be rejected"
    );

    handle.abort();
}

/// Positive control (review fix): a VALID service token is ACCEPTED by the auth layer, and a VALID
/// capability is ACCEPTED by the per-task layer — so the gate is not "reject everything" (which would
/// pass the rejection-only assertions above while being broken).
#[tokio::test]
async fn core_accepts_a_valid_service_token_and_a_valid_capability() {
    let (base, c, handle) = spawn_core().await;

    // A VALID service token passes the auth layer. This fixture uses the default cooperative mode
    // (`workflow.enforce = false`), so the authenticated request is accepted regardless of the
    // per-request auto-workflow preference.
    let r = c
        .post(format!("{base}/v1/tasks"))
        .header("authorization", format!("Bearer {SERVICE_TOKEN}"))
        .json(&serde_json::json!({
            "provider": "nvidia", "model": "kimi", "prompt": "hi", "intent": "implement",
            "auto_workflow": false,
        }))
        .send()
        .await
        .unwrap();
    let code = r.status().as_u16();
    assert_ne!(
        code, 401,
        "a valid service token must pass the auth layer (not 401)"
    );
    assert_eq!(
        code, 201,
        "the authenticated cooperative submit is accepted"
    );

    // A VALID capability (minted with the daemon's own signing key) passes the per-task layer: the
    // result call is NOT 401. (It is 404 because the task does not exist — proving the capability was
    // ACCEPTED and the request reached the handler.)
    let cap = TaskCapability::mint(
        &SIGNING_KEY,
        "cap-probe-task",
        std::time::Duration::from_secs(300),
    );
    let r = c
        .get(format!("{base}/v1/tasks/cap-probe-task/result"))
        .header(HEADER_TASK_CAPABILITY, cap)
        .send()
        .await
        .unwrap();
    let code = r.status().as_u16();
    assert_ne!(
        code, 401,
        "a valid capability must pass the per-task layer (not 401)"
    );
    assert_eq!(
        code, 404,
        "the capability is accepted; the absent task then yields 404"
    );

    handle.abort();
}
