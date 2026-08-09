//! `webai-workflow` — the S6 workflow ORCHESTRATION tool (operator-side).
//!
//! Non-breaking: this binary never touches the daemon's lease-verification mode. It is the
//! operator harness for the (held) enforce flip — it creates a workflow on disk, drives it
//! through the operator-authenticated driver endpoints, and mints BOUND leases the daemon's
//! `WorkflowLeaseVerifier` will accept (which the cooperative placeholder lease is not). The
//! minted token + task id are handed to `webai-implement --workflow-lease/--workflow-task-id`.
//!
//! It reuses the daemon's config (`WEBAI_DISPATCH_CONFIG`) for the workflow dir, the loopback
//! port, the operator token, and the lease signing key, so there is one source of truth.
//!
//! Honesty (D8): minting uses the same-uid-readable signing key — bar-raising + audit, NOT
//! cryptographic non-mintability against a malicious same-uid actor.
//!
//! Subcommands:
//!   create  --workflow-id <id> --plan-revision <hash> --baseline <commit> --stages <n>
//!   activate --workflow-id <id> --plan-revision <hash> --baseline <commit> --stages <n>
//!   status [--workflow-id <id>]   (--workflow-id optional when exactly one workflow exists)
//!   list                          (all active workflows)
//!   advance [--workflow-id <id>] --command <json>  (a WorkflowCommand, e.g. {"command":"plan_review",...})
//!   mint-lease --intent implement|review|overview --task-id <id> [--workflow-id <id>] [--result-commit <c>] [--ttl-seconds <n>]
//!
//! Per-id workflows: state is keyed by `workflow_id`, so multiple plans can be active at
//! once. `--workflow-id` is optional on `status`/`advance`/`mint-lease` only when exactly one
//! workflow exists; otherwise it is required to disambiguate.

use std::collections::HashMap;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use gate::lease::mint_lease;
use webai_dispatch_core::workflow::{
    bound_lease_request, WorkflowMachine, WorkflowRecord, WorkflowStore,
};
use webai_dispatch_core::AppConfig;

const DEFAULT_LEASE_TTL_SECONDS: u64 = 600;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("webai-workflow: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let sub = args
        .next()
        .ok_or_else(|| format!("missing subcommand\n{}", usage()))?;
    let rest: Vec<String> = args.collect();
    let flags = parse_flags(&rest)?;
    let config = AppConfig::load_from_env().map_err(|e| format!("load config: {e}"))?;

    match sub.as_str() {
        "create" => cmd_create(&config, &flags),
        "activate" => cmd_activate(&config, &flags),
        "status" => cmd_http_status(&config, &flags),
        "list" => cmd_list(&config),
        "advance" => cmd_advance(&config, &flags),
        "mint-lease" => cmd_mint_lease(&config, &flags),
        "-h" | "--help" | "help" => {
            println!("{}", usage());
            Ok(())
        }
        other => Err(format!("unknown subcommand {other:?}\n{}", usage())),
    }
}

fn usage() -> String {
    "Usage: webai-workflow <create|activate|status|list|advance|mint-lease> [flags]\n  \
     create  --workflow-id <id> --plan-revision <hash> --baseline <commit> --stages <n>\n  \
     activate --workflow-id <id> --plan-revision <hash> --baseline <commit> --stages <n>\n  \
     status [--workflow-id <id>]\n  \
     list\n  \
     advance [--workflow-id <id>] --command '<WorkflowCommand json>'\n  \
     mint-lease --intent implement|review|overview --task-id <id> [--workflow-id <id>] [--result-commit <c>] [--ttl-seconds <n>]"
        .to_string()
}

/// Minimal `--key value` parser (no positional args after the subcommand).
fn parse_flags(rest: &[String]) -> Result<HashMap<String, String>, String> {
    let mut flags = HashMap::new();
    let mut it = rest.iter();
    while let Some(tok) = it.next() {
        let Some(key) = tok.strip_prefix("--") else {
            return Err(format!("expected --flag, got {tok:?}"));
        };
        let value = it
            .next()
            .ok_or_else(|| format!("--{key} requires a value"))?;
        flags.insert(key.to_string(), value.clone());
    }
    Ok(flags)
}

fn flag<'a>(flags: &'a HashMap<String, String>, key: &str) -> Result<&'a str, String> {
    flags
        .get(key)
        .map(String::as_str)
        .ok_or_else(|| format!("missing required --{key}"))
}

// ---- create (on disk, no daemon) -------------------------------------------

fn cmd_create(config: &AppConfig, flags: &HashMap<String, String>) -> Result<(), String> {
    let workflow_id = flag(flags, "workflow-id")?;
    let plan_revision = flag(flags, "plan-revision")?;
    let baseline = flag(flags, "baseline")?;
    let stages: u32 = flag(flags, "stages")?
        .parse()
        .map_err(|_| "--stages must be a positive integer".to_string())?;
    if stages == 0 {
        return Err("--stages must be >= 1".to_string());
    }
    let store = Arc::new(
        WorkflowStore::open(config.workflow.dir.clone())
            .map_err(|e| format!("open workflow store at {:?}: {e}", config.workflow.dir))?,
    );
    let machine =
        WorkflowMachine::open_or_create(store, workflow_id, plan_revision, baseline, stages)
            .map_err(|e| format!("create workflow: {e}"))?;
    let rec = machine.snapshot();
    println!(
        "{}",
        serde_json::to_string_pretty(&rec).map_err(|e| e.to_string())?
    );
    Ok(())
}

// ---- HTTP helpers (operator-authenticated) ---------------------------------

fn base_url(config: &AppConfig) -> Result<String, String> {
    let addr = config.bind_addr().map_err(|e| format!("bind addr: {e}"))?;
    Ok(format!("http://{addr}"))
}

fn operator_token(config: &AppConfig) -> Result<String, String> {
    config
        .load_operator_token()
        .map_err(|e| format!("load operator token: {e}"))?
        .ok_or_else(|| "no operator token configured (operator surface is disabled)".to_string())
}

#[tokio::main(flavor = "current_thread")]
async fn get_status_record(
    config: &AppConfig,
    workflow_id: Option<&str>,
) -> Result<WorkflowRecord, String> {
    let mut url = format!("{}/v1/workflow/status", base_url(config)?);
    // workflow_id is validated [A-Za-z0-9_-] (URL-safe), so it is appended unencoded.
    if let Some(id) = workflow_id {
        url.push_str(&format!("?workflow_id={id}"));
    }
    let token = operator_token(config)?;
    let resp = reqwest::Client::new()
        .get(&url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| format!("GET status: {e}"))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| format!("read status body: {e}"))?;
    if !status.is_success() {
        return Err(format!("status endpoint returned {status}: {body}"));
    }
    let value: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("parse status json: {e}"))?;
    let record = value
        .get("record")
        .ok_or_else(|| "status response missing 'record'".to_string())?;
    serde_json::from_value(record.clone()).map_err(|e| format!("decode WorkflowRecord: {e}"))
}

fn cmd_http_status(config: &AppConfig, flags: &HashMap<String, String>) -> Result<(), String> {
    let rec = get_status_record(config, flags.get("workflow-id").map(String::as_str))?;
    println!(
        "{}",
        serde_json::to_string_pretty(&rec).map_err(|e| e.to_string())?
    );
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn get_list(config: &AppConfig) -> Result<String, String> {
    let url = format!("{}/v1/workflow/list", base_url(config)?);
    let token = operator_token(config)?;
    let resp = reqwest::Client::new()
        .get(&url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| format!("GET list: {e}"))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| format!("read list body: {e}"))?;
    if !status.is_success() {
        return Err(format!("list endpoint returned {status}: {body}"));
    }
    Ok(body)
}

fn cmd_list(config: &AppConfig) -> Result<(), String> {
    let out = get_list(config)?;
    println!("{out}");
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn post_advance(config: &AppConfig, command_json: &str) -> Result<String, String> {
    let url = format!("{}/v1/workflow/advance", base_url(config)?);
    let token = operator_token(config)?;
    let body: serde_json::Value = serde_json::from_str(command_json)
        .map_err(|e| format!("--command is not valid json: {e}"))?;
    let resp = reqwest::Client::new()
        .post(&url)
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("POST advance: {e}"))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| format!("read advance body: {e}"))?;
    if !status.is_success() {
        return Err(format!("advance returned {status}: {text}"));
    }
    Ok(text)
}

fn cmd_advance(config: &AppConfig, flags: &HashMap<String, String>) -> Result<(), String> {
    let command = flag(flags, "command")?;
    let mut body: serde_json::Value =
        serde_json::from_str(command).map_err(|e| format!("--command is not valid json: {e}"))?;
    // Thread an optional --workflow-id into the top-level AdvanceRequest body (which workflow
    // the command targets). For an `activate` command the operator may instead place
    // workflow_id directly in the JSON; either way it ends up at the top level.
    if let Some(id) = flags.get("workflow-id") {
        let obj = body
            .as_object_mut()
            .ok_or_else(|| "--command must be a json object".to_string())?;
        // If the JSON already carries a workflow_id, the flag must agree — silently letting the
        // flag win could target the wrong workflow. A conflict is an operator error, not a default.
        if let Some(existing) = obj.get("workflow_id").and_then(|v| v.as_str()) {
            if existing != id {
                return Err(format!(
                    "--workflow-id {id:?} conflicts with workflow_id {existing:?} in --command"
                ));
            }
        }
        obj.insert(
            "workflow_id".to_string(),
            serde_json::Value::String(id.clone()),
        );
    }
    let out = post_advance(config, &body.to_string())?;
    println!("{out}");
    Ok(())
}

fn cmd_activate(config: &AppConfig, flags: &HashMap<String, String>) -> Result<(), String> {
    let workflow_id = flag(flags, "workflow-id")?;
    let plan_revision = flag(flags, "plan-revision")?;
    let baseline = flag(flags, "baseline")?;
    let stages: u32 = flag(flags, "stages")?
        .parse()
        .map_err(|_| "--stages must be a positive integer".to_string())?;
    if stages == 0 {
        return Err("--stages must be >= 1".to_string());
    }
    let command = serde_json::json!({
        "command": "activate",
        "workflow_id": workflow_id,
        "plan_revision": plan_revision,
        "baseline": baseline,
        "stages": stages,
    });
    let out = post_advance(config, &command.to_string())?;
    println!("{out}");
    Ok(())
}

// ---- mint-lease (status -> bound request -> mint) --------------------------

const MAX_WORKFLOW_TASK_ID_LEN: usize = 128;

/// Same charset the daemon's accept boundary enforces — validate LOCALLY so mint-lease never
/// prints a short-TTL single-use token paired with a task id the daemon will reject.
fn validate_workflow_task_id_arg(id: &str) -> Result<(), String> {
    let valid = !id.is_empty()
        && id.len() <= MAX_WORKFLOW_TASK_ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if valid {
        Ok(())
    } else {
        Err("workflow_task_id must be 1..=128 ASCII [A-Za-z0-9_-] characters".to_string())
    }
}

/// Resolve + validate the task id for a mint. implement/review/overview ALL MUST carry a valid task
/// id (the executor sends it as workflow_task_id and the daemon binds + reserves it to the lease).
/// Phase 0c item 3 made overview task-bound (single-use overview run), so — like implement/review —
/// an absent id is rejected here instead of minting a lease the daemon will necessarily reject.
fn workflow_task_id_for_mint<'a>(
    flags: &'a HashMap<String, String>,
    intent: &str,
) -> Result<&'a str, String> {
    match intent {
        "implement" | "review" | "overview" => {
            let id = flag(flags, "task-id")?;
            validate_workflow_task_id_arg(id)?;
            Ok(id)
        }
        other => Err(format!(
            "unknown transition intent {other:?} (expected implement|review|overview)"
        )),
    }
}

fn cmd_mint_lease(config: &AppConfig, flags: &HashMap<String, String>) -> Result<(), String> {
    let intent = flag(flags, "intent")?;
    // implement/review/overview must all emit the task id the executor will send (overview is
    // task-bound + single-use as of Phase 0c item 3). Validate locally so mint-lease never prints
    // a single-use token paired with a body id the daemon will necessarily reject (burning it).
    let task_id = workflow_task_id_for_mint(flags, intent)?;
    let result_commit = flags.get("result-commit").map(String::as_str);
    let ttl = flags
        .get("ttl-seconds")
        .map(|s| s.parse::<u64>())
        .transpose()
        .map_err(|_| "--ttl-seconds must be an integer".to_string())?
        .unwrap_or(DEFAULT_LEASE_TTL_SECONDS);

    let record = get_status_record(config, flags.get("workflow-id").map(String::as_str))?;
    let request = bound_lease_request(&record, intent, task_id, result_commit)
        .map_err(|e| format!("derive bound lease: {e}"))?;
    let key = config
        .load_or_create_signing_key()
        .map_err(|e| format!("load signing key: {e}"))?;
    let token = mint_lease(&key, request, Duration::from_secs(ttl));
    // Emit both so the caller can pass them to webai-implement verbatim. All three intents
    // (implement/review/overview) now carry a real task_id (overview is task-bound, item 3).
    let out = serde_json::json!({
        "intent": intent,
        "workflow_lease": token,
        "workflow_task_id": task_id,
        "ttl_seconds": ttl,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    /// R-prereq-1: implement/review mints require a task id (else the emitted pair would burn a
    /// single-use lease at the daemon); the error is raised before any status fetch / mint.
    #[test]
    fn mint_task_id_is_required_for_task_bound_intents() {
        let err = workflow_task_id_for_mint(
            &flags(&[("intent", "review"), ("result-commit", "c1")]),
            "review",
        )
        .unwrap_err();
        assert!(err.contains("missing required --task-id"));

        let err =
            workflow_task_id_for_mint(&flags(&[("intent", "implement")]), "implement").unwrap_err();
        assert!(err.contains("missing required --task-id"));
    }

    #[test]
    fn mint_task_id_is_validated_before_minting() {
        let err = workflow_task_id_for_mint(
            &flags(&[("intent", "implement"), ("task-id", "bad id")]),
            "implement",
        )
        .unwrap_err();
        assert!(err.contains("[A-Za-z0-9_-]"));

        let err = workflow_task_id_for_mint(
            &flags(&[("intent", "review"), ("task-id", "../bad")]),
            "review",
        )
        .unwrap_err();
        assert!(err.contains("[A-Za-z0-9_-]"));
    }

    #[test]
    fn overview_mint_requires_a_task_id() {
        // Phase 0c item 3: overview is task-bound (single-use overview run), so a mint without a
        // --task-id is rejected up front — exactly like implement/review.
        let err =
            workflow_task_id_for_mint(&flags(&[("intent", "overview")]), "overview").unwrap_err();
        assert!(err.contains("missing required --task-id"));

        // A malformed overview task id is rejected too.
        let err = workflow_task_id_for_mint(
            &flags(&[("intent", "overview"), ("task-id", "bad id")]),
            "overview",
        )
        .unwrap_err();
        assert!(err.contains("[A-Za-z0-9_-]"));

        // A valid id is accepted and echoed.
        let valid = flags(&[("intent", "overview"), ("task-id", "ov-task")]);
        let ok = workflow_task_id_for_mint(&valid, "overview").unwrap();
        assert_eq!(ok, "ov-task");
    }
}
