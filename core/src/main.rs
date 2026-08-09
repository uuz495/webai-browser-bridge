use tracing::info;
use tracing_subscriber::{fmt, EnvFilter};
use webai_dispatch_core::{build_router, AppConfig, AppState};

/// Initialize the global `tracing` subscriber exactly once, before the daemon
/// serves any request.
///
/// - `WEBAI_LOG` is the env-filter directive (e.g. `info`,
///   `webai_dispatch_core=debug`). It defaults to a sane `info` level when the
///   variable is unset or empty.
/// - `WEBAI_LOG_FORMAT=json` switches the formatter to JSON output at runtime so
///   a single binary can emit either human-readable or machine-parseable logs
///   with no rebuild.
fn init_tracing() {
    let filter = EnvFilter::try_from_env("WEBAI_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    let json = std::env::var("WEBAI_LOG_FORMAT")
        .map(|value| value.eq_ignore_ascii_case("json"))
        .unwrap_or(false);
    if json {
        fmt().json().with_env_filter(filter).init();
    } else {
        fmt().with_env_filter(filter).init();
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    init_tracing();
    let config = AppConfig::load_from_env()?;
    let bind_addr = config.bind_addr()?;
    // Acquire the daemon's exclusive listening socket before opening or
    // reconciling shared state.  A second instance must fail closed without
    // mutating live sessions owned by the already-running daemon.
    let listener = tokio::net::TcpListener::bind(bind_addr).await?;
    let state = AppState::bootstrap(config)?;
    let recovered_archives = state.recover_archive_outbox()?;
    if recovered_archives > 0 {
        info!(
            recovered_archives,
            "completed interrupted archive operations"
        );
    }
    let recovery = state.recover_running_sessions().await?;
    if recovery.inspected > 0 {
        info!(
            inspected = recovery.inspected,
            finalized = recovery.finalized,
            resumed = recovery.resumed,
            marked_error = recovery.marked_error,
            "crash recovery completed"
        );
    }
    let recovered_pending = state.recover_pending_sessions()?;
    if recovered_pending > 0 {
        info!(
            recovered_pending,
            "recreated queued/deferred dispatch waiters at startup"
        );
    }
    let reconciled_workflows = state.reconcile_workflows();
    if reconciled_workflows > 0 {
        info!(
            reconciled_workflows,
            "workflow auto-reconcile abandoned wedged in-flight tasks at startup"
        );
    }
    state.spawn_maintenance_tasks();
    let app = build_router(state).into_make_service_with_connect_info::<std::net::SocketAddr>();
    info!(%bind_addr, "webai-dispatch listening");
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
