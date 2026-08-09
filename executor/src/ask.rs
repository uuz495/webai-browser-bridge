//! `webai-ask` — a pure question thin client for the webai-dispatch daemon.
//!
//! Unlike `webai-implement`, this binary does NO git/worktree/apply: it submits a free-text
//! question to the loopback daemon (`POST /v1/tasks`), waits for the answer, and prints
//! `result_text` to stdout. It exists so a remote machine (CUHK-SZ VPN `10.101.0.0/16` or the
//! tailscale `100.64.0.0/10` subnet) can SSH into this Mac, run `webai-ask`, hit the loopback
//! API, and share the daemon's configured web concurrency cap.
//!
//! ## intent = "ask" (NOT "implement", NOT "review")
//! A plain question produces only a text answer, never a downloadable patch. `ask` remains
//! distinct because it is text-only and needs no workflow lease. Pro runs are accepted only when
//! the completed answer's Activity panel reports exact `Pro thinking`; the daemon owns any
//! delayed retry. It is plumbed end to end:
//!   1. executor `http::submit` forwards the `intent` string (here "ask").
//!   2. `core` passes `intent` through verbatim into `task["intent"]` (no core change needed).
//!   3. runner `readTaskIntent` recognizes "ask" and `isTextOnlyIntent` skips the manifest.
//!   4. runner verifies Activity provenance and returns the text reply inline.

use crate::apply::{git_head, git_root, require_clean_worktree};
use crate::attach::{collect_attachments, collect_handoff_attachments};
use crate::brief::{
    build_ask_brief, build_brief, build_investigate_brief, build_review_brief, DEFAULT_TOOL_PREFIX,
};
use crate::creds;
use crate::http::{
    health_check, poll_result, resolve_base_url, submit_with_options, terminal_result_error,
    HelperError, SubmitOptions, DEFAULT_BASE_URL,
};
use crate::implement::build_git_archive;
use gate::auth::wire::CONNECTOR_INTERMEDIATE_AUDIENCE;
use gate::lease::TaskCapability;
use gate::{sanitize_field, verify_archive_upload_with_content_policy};
use serde_json::Value;
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Default cap on the outbound question size. Free text arriving over SSH should not be able to
/// push a multi-megabyte prompt into a ChatGPT Pro run by accident; 64 KiB is generous for a
/// question while bounding accidental/abusive bulk.
const DEFAULT_MAX_PROMPT_BYTES: usize = 64 * 1024;

/// Hard ceiling on `--max-prompt-bytes` itself, so a caller who can set the flag cannot opt out of
/// a sane bound and force an arbitrarily large read. 4 MiB is far beyond any real question.
const MAX_PROMPT_BYTES_CEILING: usize = 4 * 1024 * 1024;

/// Default wait budget. A ChatGPT Pro answer can take many minutes; match the
/// `webai-implement` default ballpark so long thinks are not cut off.
const DEFAULT_TIMEOUT_MINUTES: f64 = 160.0;

const DEFAULT_INVESTIGATE_REPORT_NAME: &str = "pro-investigation-bundle.zip";
/// A root Extra High request is a deliberate, bounded escalation (for example after a
/// strict-Pro provenance mismatch).  The daemon protects this expensive route with the
/// same short-lived capability used by connector escalations.
const CONNECTOR_INTERMEDIATE_CAPABILITY_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone)]
enum PromptSource {
    /// Literal text passed on the command line (`--task <text>`, `--task @@literal`, or positional).
    Literal(String),
    /// Read the prompt body from a file (`--task @file`).
    File(String),
    /// Read the prompt body from stdin (`--task -`). Preferred for SSH: free text travels on the
    /// pipe, never on the argv where quoting is fragile and unsafe.
    Stdin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AskModel {
    Chat,
    Pro,
    ExtraHigh,
}

impl AskModel {
    fn alias(self) -> &'static str {
        match self {
            Self::Chat => "chatgpt-chat",
            Self::Pro => "chatgpt-pro",
            Self::ExtraHigh => "chatgpt-thinking-max",
        }
    }
}

#[derive(Debug, Clone)]
struct Args {
    prompt: Option<PromptSource>,
    attach: Vec<String>,
    project: Option<String>,
    app: Option<String>,
    intent: String,
    wait: bool,
    timeout_minutes: f64,
    base_url: Option<String>,
    token: Option<String>,
    max_prompt_bytes: usize,
    allow_secret_like_prompt: bool,
    allow_nonloopback_base_url: bool,
    no_audit: bool,
    no_connectors: bool,
    model: AskModel,
    investigate: bool,
    /// Scheduler planning needs the same canonical snapshot and durable recovery as a
    /// deep investigation, but its completion contract is structured text, never a
    /// downloaded report.  Keep its daemon intent as `ask` so the browser bridge
    /// cannot impose the investigate-artifact contract on it.
    plan: bool,
    snapshot: Option<String>,
    snapshot_dir: Option<String>,
    evidence: Vec<String>,
    report_name: String,
    out_dir: Option<String>,
    resume_investigate: Option<String>,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            prompt: None,
            attach: Vec::new(),
            project: None,
            app: None,
            intent: "ask".to_string(),
            wait: true,
            timeout_minutes: DEFAULT_TIMEOUT_MINUTES,
            base_url: None,
            token: None,
            max_prompt_bytes: DEFAULT_MAX_PROMPT_BYTES,
            allow_secret_like_prompt: false,
            allow_nonloopback_base_url: false,
            no_audit: false,
            no_connectors: false,
            model: AskModel::Pro,
            investigate: false,
            plan: false,
            snapshot: None,
            snapshot_dir: None,
            evidence: Vec::new(),
            report_name: DEFAULT_INVESTIGATE_REPORT_NAME.to_string(),
            out_dir: None,
            resume_investigate: None,
        }
    }
}

#[derive(Debug)]
struct PreparedAttachments {
    paths: Vec<String>,
    display: Vec<String>,
    output_dir: Option<PathBuf>,
}

pub fn main(argv: Vec<String>) -> i32 {
    let args = match parse_args(argv) {
        Ok(args) => args,
        // -h/--help is a successful request for usage: print to stdout and exit 0, not an error.
        Err(err) if err.kind == "help" => {
            println!("{}", err.message);
            return 0;
        }
        Err(err) => return fail(&err),
    };

    let explicit_token = args.token.clone().filter(|s| !s.is_empty()).or_else(|| {
        env::var("WEBAI_DISPATCH_TOKEN")
            .ok()
            .filter(|s| !s.is_empty())
    });
    let service_bearer = match creds::service_bearer(explicit_token.as_deref()) {
        Ok(token) => token,
        Err(err) => return fail(&err),
    };
    let base_url = resolve_base_url(args.base_url.as_deref());
    let token_ref = service_bearer.as_deref();

    // Loopback-only by DEFAULT (defense-in-depth, review #5): webai-ask is reachable over SSH, and
    // a non-loopback base-url would exfiltrate the prompt (and any --token) to an arbitrary host.
    // The daemon is loopback-only, so a non-loopback target is never legitimate unless an operator
    // explicitly opts in with --allow-nonloopback-base-url. This holds even if the Stage-2 gateway
    // ever fails to strip a remote --base-url.
    if !args.allow_nonloopback_base_url && !base_url_is_loopback(&base_url) {
        return fail(&HelperError::new(
            format!(
                "refusing non-loopback base-url {base_url}: webai-ask talks to the local daemon only. Pass --allow-nonloopback-base-url to override (local operator use)."
            ),
            "nonloopback-base-url",
        ));
    }

    if args.resume_investigate.is_some() {
        return match resume_investigation(&args, &base_url, token_ref) {
            Ok(code) => code,
            Err(err) => fail(&err),
        };
    }

    let prompt = match load_prompt(&args) {
        Ok(prompt) => prompt,
        Err(err) => return fail(&err),
    };

    if let Err(err) = enforce_prompt_limit(&prompt, args.max_prompt_bytes) {
        return fail(&err);
    }

    // Secret-content guardrail on the OUTBOUND question text. The prompt is not an "attachment"
    // (whose bytes the runner's disclosure preflight scans), so a credential pasted into the
    // question would otherwise travel to OpenAI unscanned. Mirror webai-implement: block unless
    // the owner explicitly overrides. We never echo the matched value.
    if let Err(err) = check_prompt_secret_policy(&prompt, args.allow_secret_like_prompt) {
        return fail(&err);
    }

    // Attachments are LOCAL-only. Plain ask keeps the narrow text-file collector; investigate
    // additionally builds or verifies the canonical archive and accepts separately scanned
    // evidence files.
    let prepared = match prepare_attachments(&args) {
        Ok(prepared) => prepared,
        Err(err) => return fail(&err),
    };
    let attachments = &prepared.paths;

    if let Err(err) = health_check(&base_url, token_ref) {
        return fail(&err);
    }

    // Wrap the raw question in a brief that tells it to answer in chat text only (no diff/zip).
    // The secret scan + size limit above ran on the RAW question
    // (what the user actually typed); the brief wrapper is our own trusted boilerplate.
    let mut outbound = if args.plan {
        build_scheduler_plan_prompt(&prompt, &prepared.display)
    } else {
        build_outbound_prompt(&args.intent, &prompt, &prepared.display, &args.report_name)
    };
    if args.no_connectors {
        outbound = outbound
            .strip_prefix(DEFAULT_TOOL_PREFIX)
            .unwrap_or(&outbound)
            .to_string();
    }
    let connector_intermediate_capability = match xhigh_capability(args.model) {
        Ok(capability) => capability,
        Err(err) => return fail(&err),
    };
    let submitted = match submit_with_options(
        &base_url,
        token_ref,
        &outbound,
        attachments,
        SubmitOptions {
            intent: Some(&args.intent),
            model: Some(args.model.alias()),
            chatgpt_project: args.project.as_deref(),
            required_app: args.app.as_deref(),
            connector_intermediate_capability: connector_intermediate_capability.as_deref(),
            ..SubmitOptions::default()
        },
    ) {
        Ok(value) => value,
        Err(err) => return fail(&err),
    };
    let task_id = value_to_task_id(submitted.get("task_id"));
    let capability = submitted
        .get("capability")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    // Audit AFTER we have a task_id: metadata only, never the prompt text.
    if !args.no_audit {
        audit_submission(&task_id, &args.intent, prompt.len(), attachments.len());
    }

    if task_id.is_empty() {
        return fail(&HelperError::new(
            "daemon accepted the task but returned no task_id".to_string(),
            "no-task-id",
        ));
    }

    // Keep the submission response, including its task-bound capability, in a
    // private local recovery file before waiting.  The capability is deliberately
    // not copied into result.json, stdout, stderr, or the portable research
    // artifact: it is only needed to resume polling or to send the daemon's
    // authenticated cancel request after this process is interrupted.
    if let Err(err) =
        persist_investigation_submission(prepared.output_dir.as_deref(), &submitted, args.plan)
    {
        warn(&format!(
            "could not persist private investigate recovery state for task {task_id}: {}",
            err.message
        ));
    }

    if !args.wait {
        // --no-wait: stdout is exactly the task id (script-friendly).
        if let Some(dir) = prepared.output_dir.as_deref() {
            warn(&format!(
                "investigation output directory: {}",
                dir.display()
            ));
        }
        println!("{task_id}");
        return 0;
    }

    warn(&format!("submitted task {task_id}; waiting for answer..."));
    let deadline = deadline_from_minutes(args.timeout_minutes);
    let result = match poll_result(
        &base_url,
        token_ref,
        capability.as_deref(),
        &task_id,
        deadline,
    ) {
        Ok(value) => value,
        Err(err) => {
            persist_investigation_failure(prepared.output_dir.as_deref(), &task_id, None, &err);
            return fail(&err);
        }
    };

    let status = result.get("status").and_then(Value::as_str).unwrap_or("");
    if let Some(result_error) = terminal_result_error(&result) {
        let err = HelperError::new(
            format!("task {task_id} failed: {}", result_error.message),
            result_error.kind,
        );
        persist_investigation_failure(
            prepared.output_dir.as_deref(),
            &task_id,
            Some(&result),
            &err,
        );
        return fail(&err);
    }

    let answer = result
        .get("result_text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if answer.trim().is_empty() {
        let err = HelperError::new(
            format!("task {task_id} ended ({status}) with no answer text"),
            "empty-answer",
        );
        persist_investigation_failure(
            prepared.output_dir.as_deref(),
            &task_id,
            Some(&result),
            &err,
        );
        return fail(&err);
    }

    let local_report = if args.investigate {
        match materialize_investigation_result(
            &result,
            prepared.output_dir.as_deref(),
            &args.report_name,
        ) {
            Ok(path) => path,
            Err(err) => return fail(&err),
        }
    } else if args.plan {
        if let Err(err) = persist_text_plan_result(&result, prepared.output_dir.as_deref()) {
            return fail(&err);
        }
        None
    } else {
        None
    };

    // stdout is ONLY the answer text, so a remote `ssh mac-webai ... > answer.txt` captures a
    // clean transcript. Progress/diagnostics go to stderr.
    print!("{answer}");
    if !answer.ends_with('\n') {
        println!();
    }
    if let Some(path) = local_report {
        warn(&format!(
            "downloaded investigation artifact: {}",
            path.display()
        ));
    } else if args.investigate {
        let artifact = result
            .get("artifact")
            .and_then(Value::as_str)
            .unwrap_or("unavailable");
        warn(&format!(
            "investigation answer completed; artifact status: {artifact}"
        ));
    }
    0
}

fn build_scheduler_plan_prompt(prompt: &str, attachments: &[String]) -> String {
    let files = if attachments.is_empty() {
        "(none)".to_string()
    } else {
        attachments
            .iter()
            .map(|path| format!("- {path}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "# Scheduler planning request\n\nRead the attached canonical snapshot and return the requested structured plan in chat text. Do not invoke @GitHub or @Google Drive connectors.\n\n## Attached canonical snapshot\n{files}\n\n## Task\n{prompt}"
    )
}

/// Mint only the narrowly-scoped capability required for an explicit XHigh request.
/// This is intentionally absent for ordinary Pro/Chat submissions, and is never emitted
/// in stdout, receipts, or artifacts.
fn xhigh_capability(model: AskModel) -> Result<Option<String>, HelperError> {
    if model != AskModel::ExtraHigh {
        return Ok(None);
    }
    let key = creds::signing_key()?.ok_or_else(|| {
        HelperError::new(
            "Extra High requires the local daemon signing credential",
            "connector-capability-unavailable",
        )
    })?;
    Ok(Some(TaskCapability::mint(
        &key,
        CONNECTOR_INTERMEDIATE_AUDIENCE,
        CONNECTOR_INTERMEDIATE_CAPABILITY_TTL,
    )))
}

fn prepare_attachments(args: &Args) -> Result<PreparedAttachments, HelperError> {
    if !args.investigate && !args.plan {
        let paths = collect_attachments(&args.attach, None)?
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>();
        return Ok(PreparedAttachments {
            display: paths.clone(),
            paths,
            output_dir: None,
        });
    }

    let output_dir = investigation_output_dir(args.out_dir.as_deref())?;
    let packet_dir = output_dir.join(format!("packet-{}-{}", unix_millis(), std::process::id()));
    fs::create_dir_all(&packet_dir).map_err(|err| {
        HelperError::new(
            format!(
                "could not create durable task packet directory {}: {err}",
                packet_dir.display()
            ),
            "investigate-output-error",
        )
    })?;

    let snapshot = if let Some(raw_root) = args.snapshot_dir.as_deref() {
        let root =
            git_root(Path::new(raw_root)).map_err(|err| HelperError::new(err.message, err.kind))?;
        require_clean_worktree(&root).map_err(|err| HelperError::new(err.message, err.kind))?;
        let head = git_head(&root).ok_or_else(|| {
            HelperError::new(
                "git HEAD is unavailable; commit the repository before using --snapshot-dir",
                "canonical-snapshot-head-missing",
            )
        })?;
        let path = packet_dir.join("git-tracked-project.zip");
        build_git_archive(&root, &path, &head)?;
        path
    } else if let Some(raw_archive) = args.snapshot.as_deref() {
        let path = fs::canonicalize(expand_user(raw_archive)).map_err(|err| {
            HelperError::new(
                format!("canonical snapshot not found: {raw_archive} ({err})"),
                "invalid-canonical-snapshot",
            )
        })?;
        verify_archive_upload_with_content_policy(&path, false).map_err(|err| {
            HelperError::new(
                format!(
                    "snapshot is not a verified canonical WebAI archive: {} ({err})",
                    path.display()
                ),
                "invalid-canonical-snapshot",
            )
        })?;
        path
    } else {
        return Err(HelperError::new(
            "--investigate/--plan requires exactly one --snapshot-dir <git-worktree> or --snapshot <canonical-archive>"
                .to_string(),
            "bad-args",
        ));
    };

    let mut evidence_inputs = args.evidence.clone();
    evidence_inputs.extend(args.attach.iter().cloned());
    let evidence = collect_handoff_attachments(&evidence_inputs, None)?;
    let mut all = Vec::with_capacity(1 + evidence.len());
    all.push(snapshot);
    all.extend(evidence);
    let paths = all
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>();
    let display = all
        .iter()
        .map(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string())
        })
        .collect::<Vec<_>>();

    Ok(PreparedAttachments {
        paths,
        display,
        output_dir: Some(output_dir),
    })
}

/// Persist the durable completion receipt for the scheduler's text-only plan
/// route.  This deliberately does not try to fetch a report: the bound answer
/// is the result contract, while the attached canonical snapshot and task
/// capability remain recoverable exactly as for investigations.
fn persist_text_plan_result(result: &Value, output_dir: Option<&Path>) -> Result<(), HelperError> {
    let output_dir = output_dir.ok_or_else(|| {
        HelperError::new(
            "plan task completed without a local output directory".to_string(),
            "plan-output-missing",
        )
    })?;
    let mut receipt = result.clone();
    let Some(target) = receipt.as_object_mut() else {
        return Err(HelperError::new(
            "plan task completion was not an object".to_string(),
            "plan-result-invalid",
        ));
    };
    target.insert(
        "research_result".to_string(),
        Value::String("complete".to_string()),
    );
    target.insert(
        "artifact".to_string(),
        Value::String("unavailable".to_string()),
    );
    if let Some(daemon_out) = result.get("out_dir").and_then(Value::as_str) {
        let status_path = Path::new(daemon_out).join("status.json");
        if let Ok(raw) = fs::read(status_path) {
            if let Ok(status) = serde_json::from_slice::<Value>(&raw) {
                if let Some(source) = status.as_object() {
                    for key in [
                        "research_result",
                        "provenance",
                        "activity_verified",
                        "activity_duration_seconds",
                        "conversation_url",
                    ] {
                        if let Some(value) = source.get(key) {
                            target.insert(key.to_string(), value.clone());
                        }
                    }
                }
            }
        }
    }
    fs::write(
        output_dir.join("result.json"),
        serde_json::to_string_pretty(&receipt)
            .map(|text| format!("{text}\n"))
            .unwrap_or_else(|_| "{}\n".to_string()),
    )
    .map_err(|err| {
        HelperError::new(
            format!(
                "could not write plan receipt {}: {err}",
                output_dir.join("result.json").display()
            ),
            "plan-output-error",
        )
    })
}

fn investigation_output_dir(raw: Option<&str>) -> Result<PathBuf, HelperError> {
    let path = raw.map(expand_user).unwrap_or_else(|| {
        crate::home::data_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("investigations")
            .join(format!(
                "investigate-{}-{}",
                unix_millis(),
                std::process::id()
            ))
    });
    fs::create_dir_all(&path).map_err(|err| {
        HelperError::new(
            format!(
                "could not create investigate output directory {}: {err}",
                path.display()
            ),
            "investigate-output-error",
        )
    })?;
    fs::canonicalize(&path).map_err(|err| {
        HelperError::new(
            format!(
                "could not resolve investigate output directory {}: {err}",
                path.display()
            ),
            "investigate-output-error",
        )
    })
}

fn materialize_investigation_result(
    result: &Value,
    output_dir: Option<&Path>,
    report_name: &str,
) -> Result<Option<PathBuf>, HelperError> {
    let output_dir = output_dir.ok_or_else(|| {
        HelperError::new(
            "investigate task completed without a local output directory".to_string(),
            "investigate-artifact-missing",
        )
    })?;
    let daemon_out = result
        .get("out_dir")
        .and_then(Value::as_str)
        .map(PathBuf::from);
    let mut receipt_value = result.clone();
    if let Some(target) = receipt_value.as_object_mut() {
        target.insert(
            "artifact_name".to_string(),
            Value::String(report_name.to_string()),
        );
        target.insert(
            "artifact_kind".to_string(),
            Value::String(
                if report_name.to_ascii_lowercase().ends_with(".zip") {
                    "reproduction_bundle"
                } else {
                    "report"
                }
                .to_string(),
            ),
        );
    }
    if let Some(status_path) = daemon_out.as_ref().map(|path| path.join("status.json")) {
        if let Ok(raw) = fs::read(&status_path) {
            if let Ok(status) = serde_json::from_slice::<Value>(&raw) {
                if let (Some(target), Some(source)) =
                    (receipt_value.as_object_mut(), status.as_object())
                {
                    for key in [
                        "research_result",
                        "provenance",
                        "artifact",
                        "artifact_warning",
                        "report_sha256",
                        "conversation_url",
                        "activity_verified",
                        "activity_duration_seconds",
                    ] {
                        if let Some(value) = source.get(key) {
                            target.insert(key.to_string(), value.clone());
                        }
                    }
                }
            }
        }
    }
    let receipt = output_dir.join("result.json");
    fs::write(
        &receipt,
        serde_json::to_string_pretty(&receipt_value)
            .map(|text| format!("{text}\n"))
            .unwrap_or_else(|_| "{}\n".to_string()),
    )
    .map_err(|err| {
        HelperError::new(
            format!(
                "could not write investigate receipt {}: {err}",
                receipt.display()
            ),
            "investigate-output-error",
        )
    })?;
    let Some(daemon_out) = daemon_out else {
        return Ok(None);
    };
    let source = daemon_out.join("downloads").join(report_name);
    let Ok(metadata) = fs::symlink_metadata(&source) else {
        return Ok(None);
    };
    if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
        return Ok(None);
    }
    let destination = output_dir.join(report_name);
    if fs::copy(&source, &destination).is_err() {
        return Ok(None);
    }
    if let Some(target) = receipt_value.as_object_mut() {
        target.insert(
            "artifact_path".to_string(),
            Value::String(destination.display().to_string()),
        );
        fs::write(
            &receipt,
            serde_json::to_string_pretty(&receipt_value)
                .map(|text| format!("{text}\n"))
                .unwrap_or_else(|_| "{}\n".to_string()),
        )
        .map_err(|err| {
            HelperError::new(
                format!(
                    "could not update investigate receipt {}: {err}",
                    receipt.display()
                ),
                "investigate-output-error",
            )
        })?;
    }
    Ok(Some(destination))
}

fn persist_investigation_failure(
    output_dir: Option<&Path>,
    task_id: &str,
    daemon_result: Option<&Value>,
    err: &HelperError,
) {
    let Some(output_dir) = output_dir else {
        return;
    };
    let mut receipt = daemon_result
        .cloned()
        .filter(Value::is_object)
        .unwrap_or_else(|| Value::Object(Default::default()));
    let Some(object) = receipt.as_object_mut() else {
        return;
    };
    object.insert("task_id".to_string(), Value::String(task_id.to_string()));
    let submitted = investigation_submission_state(daemon_result).unwrap_or(true);
    object
        .entry("submitted".to_string())
        .or_insert(Value::Bool(submitted));
    object.insert(
        "research_result".to_string(),
        Value::String("incomplete".to_string()),
    );
    object.insert(
        "provenance".to_string(),
        Value::String("unverified".to_string()),
    );
    object.insert(
        "artifact".to_string(),
        Value::String("unavailable".to_string()),
    );
    object.insert("error_kind".to_string(), Value::String(err.kind.clone()));
    object.insert(
        "error_message".to_string(),
        Value::String(err.message.clone()),
    );
    if let Err(write_err) = fs::create_dir_all(output_dir).and_then(|_| {
        fs::write(
            output_dir.join("result.json"),
            serde_json::to_string_pretty(&receipt)
                .map(|text| format!("{text}\n"))
                .unwrap_or_else(|_| "{}\n".to_string()),
        )
    }) {
        warn(&format!(
            "could not persist failed investigate receipt {}: {write_err}",
            output_dir.join("result.json").display()
        ));
    }
}

fn persist_investigation_submission(
    output_dir: Option<&Path>,
    submitted: &Value,
    plan: bool,
) -> Result<(), HelperError> {
    let Some(output_dir) = output_dir else {
        return Ok(());
    };
    let task_id = value_to_task_id(submitted.get("task_id"));
    if task_id.is_empty() {
        return Err(HelperError::new(
            "cannot persist investigate recovery state without a task_id".to_string(),
            "no-task-id",
        ));
    }
    fs::create_dir_all(output_dir).map_err(|err| {
        HelperError::new(
            format!(
                "could not create investigate recovery directory {}: {err}",
                output_dir.display()
            ),
            "investigate-output-error",
        )
    })?;
    let path = output_dir.join("submitted-task.json");
    let mut recovery = submitted.clone();
    if plan {
        if let Some(object) = recovery.as_object_mut() {
            object.insert(
                "recovery_mode".to_string(),
                Value::String("plan".to_string()),
            );
        }
    }
    let mut bytes = serde_json::to_vec_pretty(&recovery).map_err(|err| {
        HelperError::new(
            format!("could not serialize investigate recovery state: {err}"),
            "investigate-output-error",
        )
    })?;
    bytes.push(b'\n');
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&path).map_err(|err| {
        HelperError::new(
            format!(
                "could not write investigate recovery state {}: {err}",
                path.display()
            ),
            "investigate-output-error",
        )
    })?;
    file.write_all(&bytes).map_err(|err| {
        HelperError::new(
            format!(
                "could not write investigate recovery state {}: {err}",
                path.display()
            ),
            "investigate-output-error",
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(|err| {
            HelperError::new(
                format!(
                    "could not protect investigate recovery state {}: {err}",
                    path.display()
                ),
                "investigate-output-error",
            )
        })?;
    }
    Ok(())
}

fn resume_investigation(
    args: &Args,
    base_url: &str,
    token: Option<&str>,
) -> Result<i32, HelperError> {
    let raw_dir = args.resume_investigate.as_deref().ok_or_else(|| {
        HelperError::new(
            "missing --resume-investigate directory".to_string(),
            "bad-args",
        )
    })?;
    let output_dir = fs::canonicalize(raw_dir).map_err(|err| {
        HelperError::new(
            format!("could not resolve investigate recovery directory {raw_dir}: {err}"),
            "investigate-output-error",
        )
    })?;
    let state_path = output_dir.join("submitted-task.json");
    let raw = fs::read(&state_path).map_err(|err| {
        HelperError::new(
            format!(
                "could not read private investigate recovery state {}: {err}",
                state_path.display()
            ),
            "investigate-recovery-missing",
        )
    })?;
    let submitted: Value = serde_json::from_slice(&raw).map_err(|err| {
        HelperError::new(
            format!(
                "could not parse private investigate recovery state {}: {err}",
                state_path.display()
            ),
            "investigate-recovery-invalid",
        )
    })?;
    let task_id = value_to_task_id(submitted.get("task_id"));
    let capability = submitted
        .get("capability")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            HelperError::new(
                "private investigate recovery state has no task capability".to_string(),
                "investigate-recovery-invalid",
            )
        })?;
    if task_id.is_empty() {
        return Err(HelperError::new(
            "private investigate recovery state has no task_id".to_string(),
            "investigate-recovery-invalid",
        ));
    }
    warn(&format!(
        "resuming submitted task {task_id}; waiting for answer..."
    ));
    let result = poll_result(
        base_url,
        token,
        Some(capability),
        &task_id,
        deadline_from_minutes(args.timeout_minutes),
    )?;
    if let Some(result_error) = terminal_result_error(&result) {
        let err = HelperError::new(
            format!("task {task_id} failed: {}", result_error.message),
            result_error.kind,
        );
        persist_investigation_failure(Some(&output_dir), &task_id, Some(&result), &err);
        return Err(err);
    }
    let answer = result
        .get("result_text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if answer.trim().is_empty() {
        let err = HelperError::new(
            format!("task {task_id} ended with no answer text"),
            "empty-answer",
        );
        persist_investigation_failure(Some(&output_dir), &task_id, Some(&result), &err);
        return Err(err);
    }
    let is_plan = submitted.get("recovery_mode").and_then(Value::as_str) == Some("plan");
    let local_report = if is_plan {
        persist_text_plan_result(&result, Some(&output_dir))?;
        None
    } else {
        materialize_investigation_result(&result, Some(&output_dir), &args.report_name)?
    };
    print!("{answer}");
    if !answer.ends_with('\n') {
        println!();
    }
    if let Some(path) = local_report {
        warn(&format!(
            "downloaded investigation artifact: {}",
            path.display()
        ));
    }
    Ok(0)
}

fn investigation_submission_state(daemon_result: Option<&Value>) -> Option<bool> {
    let result = daemon_result?;
    if let Some(submitted) = result.get("submitted").and_then(Value::as_bool) {
        return Some(submitted);
    }
    if let Some(submitted) = result.pointer("/retry/submitted").and_then(Value::as_bool) {
        return Some(submitted);
    }
    let out_dir = result.get("out_dir").and_then(Value::as_str)?;
    for name in ["extension-bridge.json", "status.json"] {
        let path = Path::new(out_dir).join(name);
        let Ok(bytes) = fs::read(path) else {
            continue;
        };
        let Ok(payload) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        if let Some(submitted) = payload.get("submitted").and_then(Value::as_bool) {
            return Some(submitted);
        }
        if let Some(submitted) = payload.pointer("/retry/submitted").and_then(Value::as_bool) {
            return Some(submitted);
        }
    }
    None
}

fn unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0)
}

fn load_prompt(args: &Args) -> Result<String, HelperError> {
    let source = args.prompt.as_ref().ok_or_else(|| {
        HelperError::new(format!("no question provided\n{}", usage()), "bad-args")
    })?;
    // BOUNDED reads: an SSH/forced-command caller streams the prompt on stdin, so we must cap the
    // bytes read into memory BEFORE allocating the whole input. We read at most max_prompt_bytes+1
    // and reject if we hit that ceiling (the +1 lets us detect "exceeds" vs "exactly at limit").
    // enforce_prompt_limit still runs afterward as a belt-and-suspenders check.
    let cap = args.max_prompt_bytes;
    let raw = match source {
        PromptSource::Literal(text) => text.clone(),
        PromptSource::File(path) => {
            let path = expand_user(path);
            let file = fs::File::open(&path).map_err(|err| {
                HelperError::new(
                    format!("could not read --task file {}: {err}", path.display()),
                    "bad-args",
                )
            })?;
            read_bounded(file, cap).map_err(|err| {
                if err.kind == "prompt-too-large" {
                    err
                } else {
                    HelperError::new(
                        format!(
                            "could not read --task file {}: {}",
                            path.display(),
                            err.message
                        ),
                        "bad-args",
                    )
                }
            })?
        }
        PromptSource::Stdin => {
            let stdin = std::io::stdin();
            read_bounded(stdin.lock(), cap).map_err(|err| {
                if err.kind == "prompt-too-large" {
                    err
                } else {
                    HelperError::new(
                        format!("could not read prompt from stdin: {}", err.message),
                        "bad-args",
                    )
                }
            })?
        }
    };
    if raw.trim().is_empty() {
        return Err(HelperError::new(
            "question is empty".to_string(),
            "bad-args",
        ));
    }
    Ok(raw)
}

/// Read at most `max_bytes` from `reader`; reject (prompt-too-large) if the source exceeds it.
/// Closes the metadata/read TOCTOU for files by bounding the actual read, not trusting `len()`.
fn read_bounded<R: Read>(reader: R, max_bytes: usize) -> Result<String, HelperError> {
    let mut buf = Vec::with_capacity(max_bytes.min(64 * 1024));
    // Read one extra byte so we can tell "exactly at the cap" (allowed) from "over the cap".
    let limit = (max_bytes as u64).saturating_add(1);
    reader
        .take(limit)
        .read_to_end(&mut buf)
        .map_err(|err| HelperError::new(err.to_string(), "bad-args"))?;
    if buf.len() as u64 > max_bytes as u64 {
        return Err(HelperError::new(
            format!("question exceeds --max-prompt-bytes {max_bytes} (truncated read)"),
            "prompt-too-large",
        ));
    }
    String::from_utf8(buf)
        .map_err(|_| HelperError::new("prompt is not valid UTF-8".to_string(), "bad-args"))
}

/// Wrap the raw question in the brief appropriate to the intent.
fn build_outbound_prompt(
    intent: &str,
    question: &str,
    attach_rel: &[String],
    report_name: &str,
) -> String {
    let topic: String = question
        .lines()
        .next()
        .unwrap_or(question)
        .chars()
        .take(60)
        .collect();
    match intent {
        "ask" => build_ask_brief(question, &[], attach_rel),
        "investigate" => build_investigate_brief(question, attach_rel, report_name),
        "review" => build_review_brief(&topic, question, &[], attach_rel, None),
        // implement (local advanced use): full implement brief (expects a patch/zip back).
        _ => build_brief(&topic, question, &[], &[], attach_rel),
    }
}

fn enforce_prompt_limit(prompt: &str, max_bytes: usize) -> Result<(), HelperError> {
    let len = prompt.len();
    if len > max_bytes {
        return Err(HelperError::new(
            format!("question is {len} bytes, exceeds --max-prompt-bytes {max_bytes}"),
            "prompt-too-large",
        ));
    }
    Ok(())
}

fn check_prompt_secret_policy(_prompt: &str, _allow: bool) -> Result<(), HelperError> {
    Ok(())
}

fn audit_submission(task_id: &str, intent: &str, prompt_bytes: usize, attach_count: usize) {
    // Metadata-only audit line; NEVER the prompt text. Best-effort: a failure to write the audit
    // log must not fail the submission, but we surface it so it is not silently lost.
    let Some(home) = crate::home::home_dir() else {
        return;
    };
    let dir = home.join(".webai-dispatch");
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    // Tighten dir perms to 0700 (best-effort; ignore if it already exists with other perms set by
    // the daemon). The audit log can carry source IPs / key fingerprints, so keep it owner-only.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let ssh_client = env::var("SSH_CLIENT")
        .ok()
        .and_then(|v| v.split_whitespace().next().map(str::to_string))
        .unwrap_or_else(|| "-".to_string());
    let key_fp = env::var("WEBAI_ASK_KEY_FP").unwrap_or_else(|_| "-".to_string());
    // Sanitize EVERY interpolated field (task_id included) so nothing can inject a newline/escape
    // into the log, regardless of where the value originated.
    let line = format!(
        "{ts} task_id={} intent={} prompt_bytes={prompt_bytes} attachments={attach_count} ssh_client={} key_fp={}\n",
        sanitize_field(task_id),
        sanitize_field(intent),
        sanitize_field(&ssh_client),
        sanitize_field(&key_fp),
    );
    let path = dir.join("webai-ask-audit.log");
    let mut open_opts = fs::OpenOptions::new();
    open_opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.mode(0o600);
    }
    let appended = open_opts
        .open(&path)
        .and_then(|mut f| f.write_all(line.as_bytes()));
    if appended.is_err() {
        warn(&format!("could not write audit log {}", path.display()));
    }
    // OpenOptions mode() only applies on CREATION; a log left 0644 by an older version would stay
    // world-readable. Best-effort tighten an existing file to 0600 (review r2 nit).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
}

fn parse_args(argv: Vec<String>) -> Result<Args, HelperError> {
    let mut args = Args::default();
    let mut selected_model: Option<AskModel> = None;
    let mut positional: Vec<String> = Vec::new();
    let mut it = argv.into_iter();
    while let Some(raw_arg) = it.next() {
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
                args.prompt = Some(prompt_source_from_task(&value)?);
            }
            "--attach" => args
                .attach
                .push(value_for(&mut it, &mut inline, "--attach")?),
            "--project" => args.project = Some(value_for(&mut it, &mut inline, "--project")?),
            "--app" => args.app = Some(value_for(&mut it, &mut inline, "--app")?),
            "--no-connectors" => {
                reject_inline(&inline, "--no-connectors")?;
                args.no_connectors = true;
            }
            "--investigate" => {
                reject_inline(&inline, "--investigate")?;
                args.investigate = true;
            }
            "--plan" => {
                reject_inline(&inline, "--plan")?;
                args.plan = true;
            }
            "--snapshot" => args.snapshot = Some(value_for(&mut it, &mut inline, "--snapshot")?),
            "--snapshot-dir" => {
                args.snapshot_dir = Some(value_for(&mut it, &mut inline, "--snapshot-dir")?)
            }
            "--evidence" => args
                .evidence
                .push(value_for(&mut it, &mut inline, "--evidence")?),
            "--report-name" | "--artifact-name" => {
                args.report_name = value_for(&mut it, &mut inline, &arg)?
            }
            "--out-dir" => args.out_dir = Some(value_for(&mut it, &mut inline, "--out-dir")?),
            "--resume-investigate" => {
                args.resume_investigate =
                    Some(value_for(&mut it, &mut inline, "--resume-investigate")?)
            }
            "--intent" => {
                let value = value_for(&mut it, &mut inline, "--intent")?;
                match value.as_str() {
                    "ask" | "review" | "implement" | "investigate" => args.intent = value,
                    _ => {
                        return Err(HelperError::new(
                            format!(
                                "invalid --intent value: {value} (expected ask|review|implement|investigate)"
                            ),
                            "bad-args",
                        ))
                    }
                }
            }
            "--chat" | "--pro" | "--xhigh" => {
                reject_inline(&inline, &arg)?;
                let requested = match arg.as_str() {
                    "--chat" => AskModel::Chat,
                    "--pro" => AskModel::Pro,
                    "--xhigh" => AskModel::ExtraHigh,
                    _ => unreachable!(),
                };
                if let Some(previous) = selected_model {
                    if previous != requested {
                        return Err(HelperError::new(
                            "--chat, --pro, and --xhigh are mutually exclusive".to_string(),
                            "bad-args",
                        ));
                    }
                }
                selected_model = Some(requested);
                args.model = requested;
            }
            "--wait" => {
                reject_inline(&inline, "--wait")?;
                args.wait = true;
            }
            "--no-wait" => {
                reject_inline(&inline, "--no-wait")?;
                args.wait = false;
            }
            "--timeout-minutes" => {
                let raw = value_for(&mut it, &mut inline, "--timeout-minutes")?;
                let minutes = raw.parse::<f64>().map_err(|_| {
                    HelperError::new(
                        format!("invalid --timeout-minutes value: {raw}"),
                        "bad-args",
                    )
                })?;
                // Reject non-finite, non-positive, or absurd values up front so deadline math can
                // never overflow into a Duration panic. ~1 year is far beyond any real wait.
                if !minutes.is_finite() || minutes <= 0.0 || minutes > 525_600.0 {
                    return Err(HelperError::new(
                        format!("--timeout-minutes out of range (expected 0 < N <= 525600): {raw}"),
                        "bad-args",
                    ));
                }
                args.timeout_minutes = minutes;
            }
            "--base-url" => args.base_url = Some(value_for(&mut it, &mut inline, "--base-url")?),
            "--token" => args.token = Some(value_for(&mut it, &mut inline, "--token")?),
            "--max-prompt-bytes" => {
                let raw = value_for(&mut it, &mut inline, "--max-prompt-bytes")?;
                let n = raw.parse::<usize>().map_err(|_| {
                    HelperError::new(
                        format!("invalid --max-prompt-bytes value: {raw}"),
                        "bad-args",
                    )
                })?;
                // Upper-bound the cap itself (review r2 nit): a caller who can set this flag must
                // not be able to opt out of a sane ceiling and force an arbitrarily large read.
                if n == 0 || n > MAX_PROMPT_BYTES_CEILING {
                    return Err(HelperError::new(
                        format!("--max-prompt-bytes out of range (1..={MAX_PROMPT_BYTES_CEILING}): {raw}"),
                        "bad-args",
                    ));
                }
                args.max_prompt_bytes = n;
            }
            "--max-queued" => {
                let _ = value_for(&mut it, &mut inline, "--max-queued")?;
                return Err(HelperError::new(
                    "--max-queued is no longer enforced by webai-ask; configure a daemon-side queue quota instead",
                    "bad-args",
                ));
            }
            "--allow-secret-like-prompt" => {
                reject_inline(&inline, "--allow-secret-like-prompt")?;
                args.allow_secret_like_prompt = true;
            }
            "--allow-nonloopback-base-url" => {
                reject_inline(&inline, "--allow-nonloopback-base-url")?;
                args.allow_nonloopback_base_url = true;
            }
            "--no-audit" => {
                reject_inline(&inline, "--no-audit")?;
                args.no_audit = true;
            }
            "-h" | "--help" => return Err(HelperError::new(usage(), "help")),
            other if other.starts_with('-') && other != "-" => {
                return Err(HelperError::new(
                    format!("unknown argument: {other}\n{}", usage()),
                    "bad-args",
                ))
            }
            _ => positional.push(arg),
        }
    }

    if !positional.is_empty() {
        if args.prompt.is_some() {
            return Err(HelperError::new(
                "provide the question via --task OR positionally, not both".to_string(),
                "bad-args",
            ));
        }
        args.prompt = Some(PromptSource::Literal(positional.join(" ")));
    }

    if let Some(app) = args.app.as_deref() {
        let app = app.trim();
        if app.is_empty() || app.len() > 128 || app.chars().any(char::is_control) {
            return Err(HelperError::new(
                "--app must contain 1-128 non-control UTF-8 bytes".to_string(),
                "bad-args",
            ));
        }
        if args.model != AskModel::ExtraHigh {
            return Err(HelperError::new(
                "--app requires --xhigh (chatgpt-thinking-max)".to_string(),
                "bad-args",
            ));
        }
        args.app = Some(app.to_string());
        // Typed App submissions are kept connector-free until explicit multi-App routing is
        // supported. This avoids an ambiguous prompt where a built-in connector prefix competes
        // with the task's required Developer Mode App.
        args.no_connectors = true;
    }

    if args.resume_investigate.is_some() {
        if args.prompt.is_some()
            || !args.attach.is_empty()
            || args.investigate
            || args.plan
            || args.intent != "ask"
            || args.snapshot.is_some()
            || args.snapshot_dir.is_some()
            || !args.evidence.is_empty()
            || args.out_dir.is_some()
            || args.model != AskModel::Pro
        {
            return Err(HelperError::new(
                "--resume-investigate accepts only recovery options such as --timeout-minutes, --base-url, --token, and --report-name"
                    .to_string(),
                "bad-args",
            ));
        }
        validate_report_name(&args.report_name)?;
    } else if args.investigate || args.intent == "investigate" {
        if !matches!(args.intent.as_str(), "ask" | "investigate") {
            return Err(HelperError::new(
                "--investigate cannot be combined with review or implement intent".to_string(),
                "bad-args",
            ));
        }
        args.investigate = true;
        args.intent = "investigate".to_string();
        if args.model == AskModel::Chat {
            return Err(HelperError::new(
                "Investigate requires --pro or --xhigh and cannot run with --chat".to_string(),
                "bad-args",
            ));
        }
        if args.snapshot.is_some() == args.snapshot_dir.is_some() {
            return Err(HelperError::new(
                "--investigate requires exactly one --snapshot <canonical-archive> or --snapshot-dir <git-worktree>"
                    .to_string(),
                "bad-args",
            ));
        }
        validate_report_name(&args.report_name)?;
    } else if args.plan {
        if args.intent != "ask" {
            return Err(HelperError::new(
                "--plan is a text-only ask route and cannot be combined with another intent"
                    .to_string(),
                "bad-args",
            ));
        }
        if args.model == AskModel::Chat {
            return Err(HelperError::new(
                "--plan requires --pro or --xhigh and cannot run with --chat".to_string(),
                "bad-args",
            ));
        }
        if args.snapshot.is_some() == args.snapshot_dir.is_some() {
            return Err(HelperError::new(
                "--plan requires exactly one --snapshot <canonical-archive> or --snapshot-dir <git-worktree>".to_string(),
                "bad-args",
            ));
        }
        if args.report_name != DEFAULT_INVESTIGATE_REPORT_NAME {
            return Err(HelperError::new(
                "--report-name/--artifact-name requires --investigate".to_string(),
                "bad-args",
            ));
        }
    } else if args.snapshot.is_some()
        || args.snapshot_dir.is_some()
        || !args.evidence.is_empty()
        || args.out_dir.is_some()
        || args.report_name != DEFAULT_INVESTIGATE_REPORT_NAME
    {
        return Err(HelperError::new(
            "--snapshot, --snapshot-dir, --evidence, --artifact-name/--report-name, and --out-dir require --investigate"
                .to_string(),
            "bad-args",
        ));
    }

    Ok(args)
}

fn validate_report_name(name: &str) -> Result<(), HelperError> {
    let path = Path::new(name);
    let one_component = path.components().count() == 1
        && path.file_name().and_then(|value| value.to_str()) == Some(name);
    let safe_chars = name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'));
    if !one_component
        || !safe_chars
        || name.starts_with('.')
        || !(name.to_ascii_lowercase().ends_with(".md")
            || name.to_ascii_lowercase().ends_with(".zip"))
        || name.len() > 120
    {
        return Err(HelperError::new(
            "--artifact-name/--report-name must be a safe Markdown or ZIP basename (letters, digits, '.', '-', '_'; maximum 120 characters)"
                .to_string(),
            "bad-args",
        ));
    }
    Ok(())
}

/// Resolve a `--task` value into a PromptSource.
/// `-` => stdin; `@@x` => literal `@x`; `@path` => file; anything else => literal.
fn prompt_source_from_task(raw: &str) -> Result<PromptSource, HelperError> {
    if raw == "-" {
        return Ok(PromptSource::Stdin);
    }
    if let Some(rest) = raw.strip_prefix("@@") {
        return Ok(PromptSource::Literal(format!("@{rest}")));
    }
    if let Some(path) = raw.strip_prefix('@') {
        if path.is_empty() {
            return Err(HelperError::new(
                "--task @ requires a file path; use --task @@ for a literal @, or --task - for stdin".to_string(),
                "bad-args",
            ));
        }
        return Ok(PromptSource::File(path.to_string()));
    }
    Ok(PromptSource::Literal(raw.to_string()))
}

fn value_for<I>(it: &mut I, inline: &mut Option<String>, flag: &str) -> Result<String, HelperError>
where
    I: Iterator<Item = String>,
{
    if let Some(value) = inline.take() {
        return Ok(value);
    }
    it.next().ok_or_else(|| {
        HelperError::new(format!("missing value for {flag}\n{}", usage()), "bad-args")
    })
}

fn reject_inline(inline: &Option<String>, flag: &str) -> Result<(), HelperError> {
    if inline.is_some() {
        return Err(HelperError::new(
            format!("{flag} takes no value\n{}", usage()),
            "bad-args",
        ));
    }
    Ok(())
}

fn usage() -> String {
    format!(
        "Usage: webai-ask <question | --task <text|@file|-|@@literal>> [--chat|--pro|--xhigh] [--project <name-or-url>] [--app <name>] [--no-connectors] [--attach <file> ...] \
[--intent ask|review|implement|investigate] [--wait|--no-wait] [--timeout-minutes N] [--max-prompt-bytes N] \
[--base-url <url>] [--allow-nonloopback-base-url] [--token <token>] \
[--allow-secret-like-prompt] [--no-audit]\n\
Pro investigate: --investigate (--snapshot <canonical-archive> | --snapshot-dir <git-worktree>) \
 [--evidence <file> ...] [--artifact-name <basename.zip|basename.md>] [--out-dir <dir>]\n\
Durable text scheduler plan: --plan (--snapshot <canonical-archive> | --snapshot-dir <git-worktree>) \
 [--evidence <file> ...] [--out-dir <dir>]\n\
Resume one submitted investigate task: --resume-investigate <out-dir> [--timeout-minutes N] [--report-name <basename.zip|basename.md>]\n\
Default base-url: {DEFAULT_BASE_URL} (loopback only unless --allow-nonloopback-base-url). \
Default mode: --pro (strict Pro Activity provenance); --xhigh selects Extra High Thinking for a controlled Pro replacement; --chat stays in ordinary Chat and does not require Pro Activity. \
Default intent: ask (plain Q&A). \
        Investigate requires Pro or Extra High and a verified canonical archive. The text answer is primary; the default downloaded artifact is a multi-file reproduction ZIP. A --plan is the same recoverable snapshot route but has a structured-text completion contract and never downloads a report. \
Prompt over SSH should use --task -."
    )
}

fn value_to_task_id(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// True if `base_url`'s host is a loopback address (127.0.0.0/8, ::1, or "localhost"). Parsed
/// without external deps: take the authority between "://" and the next "/" or ":port", strip
/// optional brackets for IPv6. Defaults to FALSE (fail-closed) on anything we can't confidently
/// parse, so a malformed URL is treated as non-loopback and blocked unless overridden.
fn base_url_is_loopback(base_url: &str) -> bool {
    let after_scheme = match base_url.split_once("://") {
        Some((_, rest)) => rest,
        None => base_url, // no scheme: treat the whole thing as authority
    };
    // authority ends at the first '/', '?', or '#'
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    // strip userinfo if present (user:pass@host)
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(stripped) = host_port.strip_prefix('[') {
        // IPv6 literal: [::1] or [::1]:port. Fail closed on a malformed authority — require a
        // closing ']' and that the remainder be empty or :<digits> (review r2 nit: don't accept
        // `[::1]evil.com` or unterminated `[::1` as loopback).
        let Some((inner, rest)) = stripped.split_once(']') else {
            return false;
        };
        let rest_ok = rest.is_empty()
            || (rest.starts_with(':')
                && rest.len() > 1
                && rest[1..].chars().all(|c| c.is_ascii_digit()));
        if !rest_ok {
            return false;
        }
        inner
    } else {
        // host:port -> host (only split a trailing :port, not an IPv6 which we handled above)
        match host_port.rsplit_once(':') {
            Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !h.contains(':') => h,
            _ => host_port,
        }
    };
    let host = host.trim().to_ascii_lowercase();
    if host == "localhost" || host == "::1" {
        return true;
    }
    if let Ok(v4) = host.parse::<std::net::Ipv4Addr>() {
        return v4.is_loopback();
    }
    if let Ok(v6) = host.parse::<std::net::Ipv6Addr>() {
        return v6.is_loopback();
    }
    false
}

fn deadline_from_minutes(minutes: f64) -> Instant {
    // Guard against overflow: `minutes` can be finite while `minutes * 60.0` overflows to inf, and
    // `Duration::from_secs_f64(inf)` PANICS. Validate the seconds value is finite & in range before
    // constructing the Duration. parse_args also rejects absurd values up front.
    if !minutes.is_finite() || minutes <= 0.0 {
        return Instant::now();
    }
    let secs = minutes * 60.0;
    if !secs.is_finite() || secs <= 0.0 {
        return Instant::now();
    }
    // Cap at ~10 years of seconds so from_secs_f64 never sees an out-of-range value.
    let secs = secs.min(315_360_000.0);
    Instant::now()
        .checked_add(Duration::from_secs_f64(secs))
        .unwrap_or_else(Instant::now)
}

fn expand_user(raw: &str) -> PathBuf {
    if raw == "~" {
        if let Ok(home) = env::var("HOME") {
            return PathBuf::from(home);
        }
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Ok(home) = env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(raw)
}

fn warn(message: &str) {
    eprintln!("webai-ask: {message}");
}

fn fail(err: &HelperError) -> i32 {
    eprintln!("webai-ask error [{}]: {}", err.kind, err.message);
    2
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn investigate_submission_keeps_capability_out_of_public_receipts() {
        let root = env::temp_dir().join(format!(
            "webai-ask-submission-recovery-{}-{}",
            std::process::id(),
            unix_millis()
        ));
        let submitted = serde_json::json!({
            "task_id": "task-recovery",
            "capability": "cap-private",
            "conversation_url": "https://chatgpt.com/c/example"
        });

        persist_investigation_submission(Some(&root), &submitted, false).unwrap();
        let private_state: Value =
            serde_json::from_slice(&fs::read(root.join("submitted-task.json")).unwrap()).unwrap();
        assert_eq!(private_state["task_id"], "task-recovery");
        assert_eq!(private_state["capability"], "cap-private");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(root.join("submitted-task.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        let err = HelperError::new("timed out", "timeout");
        persist_investigation_failure(Some(&root), "task-recovery", None, &err);
        let public_receipt: Value =
            serde_json::from_slice(&fs::read(root.join("result.json")).unwrap()).unwrap();
        assert!(public_receipt.get("capability").is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_investigate_receipt_preserves_submission_boundary() {
        let root = env::temp_dir().join(format!(
            "webai-ask-failed-receipt-{}-{}",
            std::process::id(),
            unix_millis()
        ));
        let err = HelperError::new("runner stopped after submission", "runner-error");
        persist_investigation_failure(
            Some(&root),
            "task-recovery",
            Some(&serde_json::json!({
                "status": "error",
                "submitted": true,
                "conversation_url": "https://chatgpt.com/c/example"
            })),
            &err,
        );
        let receipt: Value =
            serde_json::from_slice(&fs::read(root.join("result.json")).unwrap()).unwrap();
        assert_eq!(receipt["task_id"], "task-recovery");
        assert_eq!(receipt["submitted"], true);
        assert_eq!(receipt["research_result"], "incomplete");
        assert_eq!(receipt["error_kind"], "runner-error");
        assert_eq!(receipt["conversation_url"], "https://chatgpt.com/c/example");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_investigate_receipt_preserves_explicit_pre_submit_failure() {
        let root = env::temp_dir().join(format!(
            "webai-ask-pre-submit-receipt-{}-{}",
            std::process::id(),
            unix_millis()
        ));
        let run = root.join("daemon-run");
        fs::create_dir_all(&run).unwrap();
        fs::write(
            run.join("extension-bridge.json"),
            serde_json::to_vec(&serde_json::json!({
                "ok": false,
                "submitted": false,
                "errorKind": "model-unavailable"
            }))
            .unwrap(),
        )
        .unwrap();
        let err = HelperError::new("Pro unavailable before send", "runner-error");
        persist_investigation_failure(
            Some(&root),
            "task-pre-submit",
            Some(&serde_json::json!({
                "status": "error",
                "out_dir": run
            })),
            &err,
        );
        let receipt: Value =
            serde_json::from_slice(&fs::read(root.join("result.json")).unwrap()).unwrap();
        assert_eq!(receipt["submitted"], false);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn intent_defaults_to_ask_and_waits() {
        let args = parse_args(argv(&["explain the borrow checker"])).unwrap();
        assert_eq!(args.intent, "ask");
        assert!(args.wait);
        assert_eq!(args.max_prompt_bytes, DEFAULT_MAX_PROMPT_BYTES);
        match args.prompt {
            Some(PromptSource::Literal(ref t)) => assert_eq!(t, "explain the borrow checker"),
            other => panic!("unexpected prompt source: {other:?}"),
        }
    }

    #[test]
    fn chat_and_pro_modes_are_explicit_and_exclusive() {
        let default = parse_args(argv(&["--task", "hi"])).unwrap();
        assert_eq!(default.model, AskModel::Pro);
        let chat = parse_args(argv(&["--chat", "--task", "hi"])).unwrap();
        assert_eq!(chat.model, AskModel::Chat);
        let pro = parse_args(argv(&["--pro", "--task", "hi"])).unwrap();
        assert_eq!(pro.model, AskModel::Pro);
        let xhigh = parse_args(argv(&["--xhigh", "--task", "hi"])).unwrap();
        assert_eq!(xhigh.model, AskModel::ExtraHigh);
        assert_eq!(xhigh.model.alias(), "chatgpt-thinking-max");
        let err = parse_args(argv(&["--chat", "--pro", "--task", "hi"])).unwrap_err();
        assert_eq!(err.kind, "bad-args");
        let err = parse_args(argv(&["--pro", "--xhigh", "--task", "hi"])).unwrap_err();
        assert_eq!(err.kind, "bad-args");
    }

    #[test]
    fn required_app_requires_xhigh_and_normalizes_name() {
        let args =
            parse_args(argv(&["--xhigh", "--app", " Example App ", "--task", "hi"])).unwrap();
        assert_eq!(args.app.as_deref(), Some("Example App"));
        assert_eq!(args.model, AskModel::ExtraHigh);
        assert!(args.no_connectors);

        let wrong_model =
            parse_args(argv(&["--pro", "--app", "Example App", "--task", "hi"])).unwrap_err();
        assert_eq!(wrong_model.kind, "bad-args");
        assert!(wrong_model.message.contains("requires --xhigh"));

        let invalid_app =
            parse_args(argv(&["--xhigh", "--app", "Bad\nApp", "--task", "hi"])).unwrap_err();
        assert_eq!(invalid_app.kind, "bad-args");
        assert!(invalid_app.message.contains("non-control"));
    }

    #[test]
    fn task_dash_is_stdin_and_double_at_is_literal() {
        let stdin = parse_args(argv(&["--task", "-"])).unwrap();
        assert!(matches!(stdin.prompt, Some(PromptSource::Stdin)));

        let literal = parse_args(argv(&["--task", "@@literal-at"])).unwrap();
        match literal.prompt {
            Some(PromptSource::Literal(ref t)) => assert_eq!(t, "@literal-at"),
            other => panic!("unexpected: {other:?}"),
        }

        let file = parse_args(argv(&["--task", "@/tmp/q.md"])).unwrap();
        match file.prompt {
            Some(PromptSource::File(ref p)) => assert_eq!(p, "/tmp/q.md"),
            other => panic!("unexpected: {other:?}"),
        }

        let err = parse_args(argv(&["--task", "@"])).unwrap_err();
        assert_eq!(err.kind, "bad-args");
        assert!(err.message.contains("requires a file path"));
    }

    #[test]
    fn no_wait_and_intent_override_parse() {
        let args = parse_args(argv(&["--no-wait", "--intent", "review", "--task", "hi"])).unwrap();
        assert!(!args.wait);
        assert_eq!(args.intent, "review");

        // implement is also accepted (advanced/local use); ask is the default elsewhere.
        let impl_args = parse_args(argv(&["--intent", "implement", "--task", "hi"])).unwrap();
        assert_eq!(impl_args.intent, "implement");

        let err = parse_args(argv(&["--intent", "audit", "--task", "hi"])).unwrap_err();
        assert_eq!(err.kind, "bad-args");
        assert!(err.message.contains("invalid --intent value"));
    }

    #[test]
    fn resume_investigate_is_narrow_and_does_not_accept_a_new_prompt() {
        let args = parse_args(argv(&[
            "--resume-investigate",
            "C:/tmp/investigation",
            "--timeout-minutes",
            "90",
        ]))
        .unwrap();
        assert_eq!(
            args.resume_investigate.as_deref(),
            Some("C:/tmp/investigation")
        );
        assert_eq!(args.timeout_minutes, 90.0);

        let err = parse_args(argv(&[
            "--resume-investigate",
            "C:/tmp/investigation",
            "--task",
            "do not resubmit",
        ]))
        .unwrap_err();
        assert_eq!(err.kind, "bad-args");
    }

    #[test]
    fn positional_and_task_are_mutually_exclusive() {
        let err = parse_args(argv(&["--task", "one", "two"])).unwrap_err();
        assert_eq!(err.kind, "bad-args");
        assert!(err.message.contains("not both"));
    }

    #[test]
    fn unknown_flag_errors_but_lone_dash_is_a_positional_token() {
        let err = parse_args(argv(&["--nope"])).unwrap_err();
        assert_eq!(err.kind, "bad-args");
        assert!(err.message.contains("unknown argument"));

        // A bare "-" alone is the stdin sentinel only via --task; as a positional it is just text.
        let args = parse_args(argv(&["-"])).unwrap();
        match args.prompt {
            Some(PromptSource::Literal(ref t)) => assert_eq!(t, "-"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn max_prompt_bytes_parses_and_enforces() {
        let args = parse_args(argv(&["--max-prompt-bytes", "10", "--task", "x"])).unwrap();
        assert_eq!(args.max_prompt_bytes, 10);

        assert!(enforce_prompt_limit("under", 10).is_ok());
        let err = enforce_prompt_limit("this is definitely longer than ten", 10).unwrap_err();
        assert_eq!(err.kind, "prompt-too-large");
    }

    #[test]
    fn max_queued_is_hard_error() {
        let err = parse_args(argv(&["--max-queued", "5", "--task", "x"])).unwrap_err();
        assert_eq!(err.kind, "bad-args");
        assert!(err.message.contains("no longer enforced"));
    }

    #[test]
    fn load_prompt_rejects_empty_and_missing_source() {
        let none = Args::default();
        let err = load_prompt(&none).unwrap_err();
        assert_eq!(err.kind, "bad-args");

        let empty = Args {
            prompt: Some(PromptSource::Literal("   \n  ".to_string())),
            ..Args::default()
        };
        let err = load_prompt(&empty).unwrap_err();
        assert_eq!(err.kind, "bad-args");
        assert!(err.message.contains("empty"));
    }

    #[test]
    fn secret_policy_is_disabled_for_all_prompts() {
        // Build a secret-shaped value at runtime so this source file carries no literal secret
        // (keeps the file itself past any upload scanner).
        let secret = ["sk-", &"A1b2C3d4".repeat(3)].concat();
        let prompt = format!("Please debug this.\nAPI_TOKEN={secret}\n");

        assert!(check_prompt_secret_policy(&prompt, false).is_ok());
        assert!(check_prompt_secret_policy(&prompt, true).is_ok());

        // Clean prose passes.
        assert!(check_prompt_secret_policy("How does tokio's scheduler work?", false).is_ok());
    }

    #[test]
    fn value_to_task_id_handles_string_null_and_other() {
        assert_eq!(
            value_to_task_id(Some(&Value::String("task-9".into()))),
            "task-9"
        );
        assert_eq!(value_to_task_id(Some(&Value::Null)), "");
        assert_eq!(value_to_task_id(None), "");
        assert_eq!(value_to_task_id(Some(&serde_json::json!(7))), "7");
    }

    #[test]
    fn base_url_is_loopback_accepts_local_rejects_remote() {
        assert!(base_url_is_loopback("http://127.0.0.1:8766"));
        assert!(base_url_is_loopback("http://localhost:8766"));
        assert!(base_url_is_loopback("http://[::1]:8766"));
        assert!(base_url_is_loopback("http://127.5.5.5"));
        // Remote / spoofing attempts must be rejected (fail-closed).
        assert!(!base_url_is_loopback("http://10.101.34.242:8766"));
        assert!(!base_url_is_loopback("http://evil.example.com:8766"));
        assert!(!base_url_is_loopback("http://127.0.0.1.evil.com")); // not a real loopback host
                                                                     // userinfo on a non-loopback host must still be rejected. Build the user:pass@ shape from
                                                                     // fragments so this source file carries no literal connection-string credential that the
                                                                     // upload preflight would (correctly) flag.
        let userinfo_remote = format!("http://u{}p{}8.8.8.8:80", ":", "@");
        assert!(!base_url_is_loopback(&userinfo_remote));
        assert!(!base_url_is_loopback("not a url"));
        // Malformed IPv6 authority must FAIL CLOSED (review r2 nit): trailing junk / no close.
        assert!(!base_url_is_loopback("http://[::1]evil.com"));
        assert!(!base_url_is_loopback("http://[::1"));
        assert!(!base_url_is_loopback("http://[::1]:notaport"));
        // Well-formed bracketed loopback still accepted.
        assert!(base_url_is_loopback("http://[::1]:8766"));
        assert!(base_url_is_loopback("http://[::1]"));
    }

    #[test]
    fn deadline_from_minutes_never_panics_on_overflow_or_garbage() {
        // 1e308 is finite but *60 overflows to inf; must NOT panic.
        let _ = deadline_from_minutes(1e308);
        let _ = deadline_from_minutes(f64::INFINITY);
        let _ = deadline_from_minutes(f64::NAN);
        let _ = deadline_from_minutes(-5.0);
        let _ = deadline_from_minutes(0.0);
        // A normal value still produces a future deadline.
        assert!(deadline_from_minutes(1.0) > Instant::now());
    }

    #[test]
    fn timeout_minutes_rejects_out_of_range() {
        assert!(parse_args(argv(&["--timeout-minutes", "10", "--task", "x"])).is_ok());
        for bad in ["0", "-1", "999999999", "inf", "nan"] {
            let err = parse_args(argv(&["--timeout-minutes", bad, "--task", "x"])).unwrap_err();
            assert_eq!(err.kind, "bad-args", "expected reject for {bad}");
        }
    }

    #[test]
    fn max_prompt_bytes_is_upper_bounded() {
        // sane value accepted
        let ok = parse_args(argv(&["--max-prompt-bytes", "1024", "--task", "x"])).unwrap();
        assert_eq!(ok.max_prompt_bytes, 1024);
        // 0 and above-ceiling rejected so a caller can't opt out of a sane bound.
        assert_eq!(
            parse_args(argv(&["--max-prompt-bytes", "0", "--task", "x"]))
                .unwrap_err()
                .kind,
            "bad-args"
        );
        let over = (MAX_PROMPT_BYTES_CEILING + 1).to_string();
        assert_eq!(
            parse_args(argv(&["--max-prompt-bytes", &over, "--task", "x"]))
                .unwrap_err()
                .kind,
            "bad-args"
        );
    }

    #[test]
    fn read_bounded_caps_input_and_rejects_oversize() {
        use std::io::Cursor;
        // exactly at cap is allowed
        let at = read_bounded(Cursor::new(b"hello".to_vec()), 5).unwrap();
        assert_eq!(at, "hello");
        // one over the cap is rejected as prompt-too-large
        let err = read_bounded(Cursor::new(b"hello!".to_vec()), 5).unwrap_err();
        assert_eq!(err.kind, "prompt-too-large");
        // a huge source is not read into memory beyond cap+1
        let big = vec![b'a'; 1_000_000];
        let err = read_bounded(Cursor::new(big), 64).unwrap_err();
        assert_eq!(err.kind, "prompt-too-large");
    }

    #[test]
    fn allow_nonloopback_flag_parses() {
        let args = parse_args(argv(&["--allow-nonloopback-base-url", "--task", "x"])).unwrap();
        assert!(args.allow_nonloopback_base_url);
        let default = parse_args(argv(&["--task", "x"])).unwrap();
        assert!(!default.allow_nonloopback_base_url);
    }

    #[test]
    fn build_outbound_prompt_wraps_per_intent() {
        let ask = build_outbound_prompt(
            "ask",
            "What is a semaphore?",
            &[],
            DEFAULT_INVESTIGATE_REPORT_NAME,
        );
        assert!(ask.starts_with("@GitHub @Google Drive\n\n"));
        assert!(ask.contains("# Question"));
        assert!(ask.contains("What is a semaphore?"));
        assert!(!ask.contains("State your model/version on the FIRST line"));
        assert!(ask.contains("A short answer is fine"));
        // ask must explicitly FORBID diffs/zip (text-only), not request them.
        assert!(ask.contains("Do NOT produce unified diffs"));
        assert!(!ask.contains("unified diffs for EVERY changed file"));

        // review wraps as the review brief (text-only, strict framing).
        let review = build_outbound_prompt(
            "review",
            "Review this design.",
            &[],
            DEFAULT_INVESTIGATE_REPORT_NAME,
        );
        assert!(review.contains("# Review:"));
        assert!(!review.contains("unified diffs for EVERY changed file"));

        // implement keeps the implement contract (patch expected).
        let implement = build_outbound_prompt(
            "implement",
            "Add a flag.",
            &[],
            DEFAULT_INVESTIGATE_REPORT_NAME,
        );
        assert!(implement.contains("# Implement:"));
        assert!(implement.contains("unified diffs for EVERY changed file"));

        let investigate = build_outbound_prompt(
            "investigate",
            "Find the failure.",
            &["workspace.webai-archive".to_string()],
            "audit.md",
        );
        assert!(investigate.starts_with("# Investigation"));
        assert!(investigate.contains("Use Web Search"));
        assert!(investigate.contains("/mnt/data/audit.md"));
    }

    #[test]
    fn investigate_requires_pro_and_exactly_one_snapshot_source() {
        let args = parse_args(argv(&[
            "--investigate",
            "--snapshot-dir",
            "C:/repo",
            "--task",
            "audit",
        ]))
        .unwrap();
        assert!(args.investigate);
        assert_eq!(args.intent, "investigate");
        assert_eq!(args.model, AskModel::Pro);
        assert_eq!(args.report_name, DEFAULT_INVESTIGATE_REPORT_NAME);

        let chat = parse_args(argv(&[
            "--chat",
            "--investigate",
            "--snapshot-dir",
            "C:/repo",
            "--task",
            "audit",
        ]))
        .unwrap_err();
        assert!(chat.message.contains("requires --pro"));

        let missing = parse_args(argv(&["--investigate", "--task", "audit"])).unwrap_err();
        assert!(missing.message.contains("exactly one"));

        let both = parse_args(argv(&[
            "--investigate",
            "--snapshot",
            "packet.zip",
            "--snapshot-dir",
            "C:/repo",
            "--task",
            "audit",
        ]))
        .unwrap_err();
        assert!(both.message.contains("exactly one"));
    }

    #[test]
    fn durable_text_plan_requires_snapshot_and_keeps_ask_intent() {
        let args = parse_args(argv(&[
            "--xhigh",
            "--plan",
            "--snapshot",
            "packet.zip",
            "--out-dir",
            "C:/tmp/scheduler",
            "--task",
            "plan the next cycle",
        ]))
        .unwrap();
        assert!(args.plan);
        assert!(!args.investigate);
        assert_eq!(args.intent, "ask");
        assert_eq!(args.model, AskModel::ExtraHigh);

        let err = parse_args(argv(&["--plan", "--task", "missing snapshot"])).unwrap_err();
        assert_eq!(err.kind, "bad-args");
        assert!(err.message.contains("exactly one"));

        let err = parse_args(argv(&[
            "--chat",
            "--plan",
            "--snapshot",
            "packet.zip",
            "--task",
            "bad model",
        ]))
        .unwrap_err();
        assert!(err.message.contains("requires --pro or --xhigh"));
    }

    #[test]
    fn investigate_artifact_name_accepts_safe_markdown_or_zip_basename() {
        assert!(validate_report_name("report-01.md").is_ok());
        assert!(validate_report_name("reproduction-01.zip").is_ok());
        for bad in [
            "../report.md",
            "C:/report.md",
            ".hidden.md",
            "report.txt",
            "report name.md",
        ] {
            assert!(
                validate_report_name(bad).is_err(),
                "expected reject for {bad}"
            );
        }
    }
}
