use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
#[cfg(windows)]
use std::borrow::Cow;
use std::collections::HashMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process;
#[cfg(windows)]
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;
pub const HOST_VERSION: &str = env!("CARGO_PKG_VERSION");
const DAEMON_HEALTH_URL: &str = "http://127.0.0.1:8765/healthz";
const MAX_HEALTH_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_ANSWER_CHARS: usize = 768 * 1024;
const MAX_SCREENSHOT_BASE64_BYTES: usize = 700 * 1024;
const MAX_SNAPSHOT_STATE_BYTES: usize = 64 * 1024;
const MAX_INVESTIGATE_REPORT_BYTES: u64 = 8 * 1024 * 1024;
const MAX_INVESTIGATE_BUNDLE_BYTES: u64 = gate::PROVIDER_FILE_CEILING;
const MAX_ACTIVE_EXTENSION_TASK_IDS: usize = 10;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HostRequest {
    #[serde(rename = "type")]
    kind: String,
    protocol_version: u32,
    #[serde(default)]
    request_id: Option<String>,
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    nonce: Option<String>,
    #[serde(default)]
    submitted: Option<bool>,
    #[serde(default)]
    task_ok: Option<bool>,
    #[serde(default)]
    answer: Option<String>,
    #[serde(default)]
    model_text: Option<String>,
    #[serde(default)]
    conversation_url: Option<String>,
    #[serde(default)]
    conversation_title: Option<String>,
    #[serde(default)]
    progress_phase: Option<String>,
    #[serde(default)]
    prompt_sha256: Option<String>,
    #[serde(default)]
    user_turn_id: Option<String>,
    #[serde(default)]
    assistant_turn_id: Option<String>,
    #[serde(default)]
    app_binding: Option<Value>,
    #[serde(default)]
    error_kind: Option<String>,
    #[serde(default)]
    task_error: Option<String>,
    #[serde(default)]
    clipboard_text: Option<String>,
    #[serde(default)]
    clipboard_token: Option<String>,
    #[serde(default)]
    tab_id: Option<u64>,
    #[serde(default)]
    tab_nonce: Option<String>,
    #[serde(default)]
    activity_verified: Option<bool>,
    #[serde(default)]
    activity_label: Option<String>,
    #[serde(default)]
    activity_duration_seconds: Option<f64>,
    #[serde(default)]
    conversation_verified: Option<bool>,
    #[serde(default)]
    conversation_verification_label: Option<String>,
    #[serde(default)]
    requested_model_profile: Option<String>,
    #[serde(default)]
    effective_model_profile: Option<String>,
    #[serde(default)]
    model_fallback: Option<bool>,
    #[serde(default)]
    model_fallback_reason: Option<String>,
    #[serde(default)]
    route_retry_count: Option<u64>,
    #[serde(default)]
    route_diagnostic_label: Option<String>,
    #[serde(default)]
    report_path: Option<String>,
    #[serde(default)]
    report_name: Option<String>,
    #[serde(default)]
    report_sha256: Option<String>,
    #[serde(default)]
    report_url: Option<String>,
    #[serde(default)]
    report_headers: Option<HashMap<String, String>>,
    #[serde(default)]
    provenance: Option<String>,
    #[serde(default)]
    artifact_status: Option<String>,
    #[serde(default)]
    artifact_warning: Option<String>,
    #[serde(default)]
    generated_artifacts: Vec<Value>,
    #[serde(default)]
    surface_version: Option<String>,
    #[serde(default)]
    snapshot_phase: Option<String>,
    #[serde(default)]
    screenshot_base64: Option<String>,
    #[serde(default)]
    page_url: Option<String>,
    #[serde(default)]
    page_title: Option<String>,
    #[serde(default)]
    page_state: Option<Value>,
    #[serde(default)]
    captured_at: Option<String>,
    #[serde(default)]
    bridge_state: Option<Value>,
    #[serde(default)]
    active_task_ids: Vec<String>,
    #[serde(default)]
    worker: Option<BridgeWorkerIdentity>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct HostResponse {
    ok: bool,
    protocol_version: u32,
    host_version: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<HostError>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
}

#[derive(Debug, Serialize)]
struct HostError {
    code: &'static str,
    message: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct BridgeTask {
    schema_version: u32,
    task_id: String,
    nonce: String,
    prompt: String,
    model: String,
    #[serde(default)]
    model_profile: String,
    #[serde(default)]
    result_role: String,
    #[serde(default)]
    activity_requirement: String,
    #[serde(default)]
    intent: String,
    #[serde(default)]
    required_report_name: Option<String>,
    #[serde(default)]
    report_download_dir: Option<String>,
    #[serde(default)]
    recovery_report_sha256: Option<String>,
    #[serde(default)]
    attachments: Vec<String>,
    #[serde(default)]
    tab_nonce: String,
    #[serde(default)]
    reuse_tab_nonce: Option<String>,
    #[serde(default)]
    parent_task_id: Option<String>,
    #[serde(default)]
    parent_conversation_url: Option<String>,
    #[serde(default)]
    parent_conversation_title: Option<String>,
    #[serde(default)]
    keep_open: bool,
    created_at: String,
    timeout_seconds: u64,
    #[serde(default)]
    required_worker_id: String,
    #[serde(default)]
    required_profile_directory: String,
    #[serde(default)]
    project_name: Option<String>,
    #[serde(default)]
    project_url: Option<String>,
    #[serde(default)]
    required_app: Option<String>,
    // The runner sets this only when it is retrying a prior submission-timeout
    // with the original nonce. The browser ledger remains the authoritative
    // send boundary.
    #[serde(default)]
    resume_submitted: bool,
    // The native host sets this only on same-worker re-delivery of a live
    // claimed task after the Manifest V3 worker lost its in-memory active set.
    // A recovered claim is not evidence that the browser clicked Send.
    #[serde(default)]
    claim_recovery: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct BridgeWorkerIdentity {
    worker_id: String,
    profile_directory: String,
    #[serde(default)]
    extension_version: String,
    #[serde(default)]
    surface_version: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct BridgeWorkerContract {
    schema_version: u32,
    worker_id: String,
    profile_directory: String,
    enrolled_at: String,
}

pub fn run<R: Read, W: Write>(reader: &mut R, writer: &mut W) -> io::Result<()> {
    while let Some(frame) = read_frame(reader)? {
        let response = handle_frame(&frame);
        write_frame(writer, &response)?;
        writer.flush()?;
    }
    Ok(())
}

fn handle_frame(frame: &[u8]) -> Vec<u8> {
    let request = match serde_json::from_slice::<HostRequest>(frame) {
        Ok(request) => request,
        Err(_) => {
            return serde_json::to_vec(&HostResponse {
                ok: false,
                protocol_version: PROTOCOL_VERSION,
                host_version: HOST_VERSION,
                request_id: None,
                error: Some(HostError {
                    code: "invalid-json",
                    message: "request must be a valid native-host JSON object".to_string(),
                }),
                result: None,
            })
            .expect("serialize invalid-json response");
        }
    };

    let request_id = request
        .request_id
        .clone()
        .filter(|value| !value.is_empty() && value.len() <= 128);
    let (error, result) = if request.protocol_version != PROTOCOL_VERSION {
        (
            Some(HostError {
                code: "unsupported-protocol",
                message: "protocolVersion is not supported".to_string(),
            }),
            None,
        )
    } else {
        match request.kind.as_str() {
            "ping" => (None, None),
            "daemon-health" => match daemon_health() {
                Ok(result) => (None, Some(result)),
                Err(error) => (Some(error), None),
            },
            "clipboard-swap" => match clipboard_swap(&request) {
                Ok(result) => (None, Some(result)),
                Err(error) => (Some(error), None),
            },
            "clipboard-restore" => match clipboard_restore(&request) {
                Ok(result) => (None, Some(result)),
                Err(error) => (Some(error), None),
            },
            "clipboard-paste" => match clipboard_paste() {
                Ok(result) => (None, Some(result)),
                Err(error) => (Some(error), None),
            },
            "poll-extension-task" => {
                match extension_bridge_root().and_then(|root| poll_extension_task(&root, &request))
                {
                    Ok(result) => (None, Some(result)),
                    Err(error) => (Some(error), None),
                }
            }
            "heartbeat-extension-worker" => {
                match extension_bridge_root()
                    .and_then(|root| heartbeat_extension_worker(&root, &request))
                {
                    Ok(result) => (None, Some(result)),
                    Err(error) => (Some(error), None),
                }
            }
            "record-bridge-status" => {
                match extension_bridge_root().and_then(|root| record_bridge_status(&root, &request))
                {
                    Ok(result) => (None, Some(result)),
                    Err(error) => (Some(error), None),
                }
            }
            "record-extension-task-progress" => {
                match extension_bridge_root()
                    .and_then(|root| record_extension_task_progress(&root, &request))
                {
                    Ok(result) => (None, Some(result)),
                    Err(error) => (Some(error), None),
                }
            }
            "enroll-extension-worker" => {
                match extension_bridge_root()
                    .and_then(|root| enroll_extension_worker(&root, &request))
                {
                    Ok(result) => (None, Some(result)),
                    Err(error) => (Some(error), None),
                }
            }
            "complete-extension-task" => {
                match extension_bridge_root()
                    .and_then(|root| complete_extension_task(&root, &request))
                {
                    Ok(result) => (None, Some(result)),
                    Err(error) => (Some(error), None),
                }
            }
            "stage-task-report" => {
                match extension_bridge_root().and_then(|root| stage_task_report(&root, &request)) {
                    Ok(result) => (None, Some(result)),
                    Err(error) => (Some(error), None),
                }
            }
            "download-task-report" => {
                match extension_bridge_root().and_then(|root| download_task_report(&root, &request))
                {
                    Ok(result) => (None, Some(result)),
                    Err(error) => (Some(error), None),
                }
            }
            "save-task-snapshot" => {
                match extension_bridge_root().and_then(|root| save_task_snapshot(&root, &request)) {
                    Ok(result) => (None, Some(result)),
                    Err(error) => (Some(error), None),
                }
            }
            _ => (
                Some(HostError {
                    code: "unsupported-request",
                    message: "the native bridge does not accept this request type".to_string(),
                }),
                None,
            ),
        }
    };

    serde_json::to_vec(&HostResponse {
        ok: error.is_none(),
        protocol_version: PROTOCOL_VERSION,
        host_version: HOST_VERSION,
        request_id,
        error,
        result,
    })
    .expect("serialize native-host response")
}

fn daemon_health() -> Result<Value, HostError> {
    let mut response = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .and_then(|client| client.get(DAEMON_HEALTH_URL).send())
        .map_err(|_| HostError {
            code: "daemon-unreachable",
            message: "the loopback daemon health endpoint is unreachable".to_string(),
        })?;
    if !response.status().is_success() {
        return Err(HostError {
            code: "daemon-unhealthy",
            message: "the loopback daemon health endpoint returned a non-success status"
                .to_string(),
        });
    }
    let mut bytes = Vec::with_capacity(MAX_HEALTH_RESPONSE_BYTES.min(4096));
    response
        .by_ref()
        .take((MAX_HEALTH_RESPONSE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| HostError {
            code: "daemon-invalid-response",
            message: "the daemon health response could not be read".to_string(),
        })?;
    if bytes.len() > MAX_HEALTH_RESPONSE_BYTES {
        return Err(HostError {
            code: "daemon-invalid-response",
            message: "the daemon health response exceeded the size limit".to_string(),
        });
    }
    let body = serde_json::from_slice::<Value>(&bytes).map_err(|_| HostError {
        code: "daemon-invalid-response",
        message: "the daemon health response was not valid JSON".to_string(),
    })?;
    Ok(json!({
        "baseUrl": "http://127.0.0.1:8765",
        "health": body
    }))
}

fn extension_bridge_root() -> Result<PathBuf, HostError> {
    if let Some(path) = env::var_os("WEBAI_EXTENSION_BRIDGE_DIR").filter(|value| !value.is_empty())
    {
        return Ok(PathBuf::from(path));
    }
    let home = env::var_os("USERPROFILE")
        .or_else(|| env::var_os("HOME"))
        .ok_or_else(|| HostError {
            code: "bridge-config-error",
            message: "USERPROFILE or HOME is required for the extension bridge".to_string(),
        })?;
    Ok(PathBuf::from(home)
        .join(".webai-dispatch")
        .join("extension-bridge"))
}

fn valid_task_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn valid_nonce(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn valid_profile_directory(value: &str) -> bool {
    !value.trim().is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b' ' | b'_' | b'-' | b'.'))
}

fn valid_worker_id(value: &str) -> bool {
    valid_nonce(value)
}

fn valid_report_name(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    !value.is_empty()
        && value.len() <= 240
        && (lower.ends_with(".md") || lower.ends_with(".zip"))
        && !value.contains("..")
        && value.bytes().enumerate().all(|(index, byte)| {
            byte.is_ascii_alphanumeric() || (index > 0 && matches!(byte, b'.' | b'_' | b'-'))
        })
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn valid_chatgpt_project_url(value: &str) -> bool {
    Regex::new(r"^https://chatgpt\.com/g/g-p-[A-Za-z0-9_-]+/project/?$")
        .expect("static ChatGPT project URL regex")
        .is_match(value)
}

fn valid_chatgpt_conversation_url(value: &str) -> bool {
    Regex::new(r"^https://chatgpt\.com/(?:g/g-p-[A-Za-z0-9_-]+/)?c/[A-Za-z0-9-]+/?$")
        .expect("static ChatGPT conversation URL regex")
        .is_match(value)
}

fn valid_user_turn_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':' | b'.'))
}

fn bridge_error(code: &'static str, message: impl Into<String>) -> HostError {
    HostError {
        code,
        message: message.into(),
    }
}

fn bridge_timestamp() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .to_string()
}

fn read_bridge_task(path: &Path) -> Result<BridgeTask, HostError> {
    let raw = fs::read(path)
        .map_err(|_| bridge_error("bridge-io-error", "could not read a pending extension task"))?;
    let task: BridgeTask = serde_json::from_slice(&raw).map_err(|_| {
        bridge_error(
            "bridge-invalid-task",
            "pending extension task JSON is invalid",
        )
    })?;
    if task.schema_version != 1
        || !valid_task_id(&task.task_id)
        || !valid_nonce(&task.nonce)
        || !valid_nonce(&task.tab_nonce)
        || task.prompt.is_empty()
        || task.prompt.len() > MAX_FRAME_BYTES
        || task.attachments.len() > 20
        || !valid_worker_id(&task.required_worker_id)
        || !valid_profile_directory(&task.required_profile_directory)
        || task.project_name.as_deref().is_some_and(|name| {
            name.trim().is_empty() || name.len() > 256 || name.chars().any(char::is_control)
        })
        || task
            .project_url
            .as_deref()
            .is_some_and(|url| !valid_chatgpt_project_url(url))
        || (task.intent == "investigate"
            && task
                .required_report_name
                .as_deref()
                .is_none_or(|name| !valid_report_name(name)))
        || task
            .report_download_dir
            .as_deref()
            .is_some_and(|path| path.trim().is_empty() || path.len() > 4096)
        || task
            .recovery_report_sha256
            .as_deref()
            .is_some_and(|digest| !valid_sha256(digest))
    {
        return Err(bridge_error(
            "bridge-invalid-task",
            "pending extension task failed schema or size validation",
        ));
    }
    Ok(task)
}

fn task_report_path(root: &Path, task: &BridgeTask) -> Result<PathBuf, HostError> {
    let name = task.required_report_name.as_deref().ok_or_else(|| {
        bridge_error(
            "bridge-invalid-task",
            "investigate task is missing its required report name",
        )
    })?;
    if !valid_report_name(name) {
        return Err(bridge_error(
            "bridge-invalid-task",
            "investigate task report name is invalid",
        ));
    }
    Ok(root.join("reports").join(&task.task_id).join(name))
}

fn generated_report_path(root: &Path, task_id: &str, report_name: &str) -> PathBuf {
    root.join("reports").join(task_id).join(report_name)
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn stage_task_report(root: &Path, request: &HostRequest) -> Result<Value, HostError> {
    let task_id = request
        .task_id
        .as_deref()
        .filter(|value| valid_task_id(value))
        .ok_or_else(|| bridge_error("bridge-invalid-report", "taskId is missing or invalid"))?;
    let nonce = request
        .nonce
        .as_deref()
        .filter(|value| valid_nonce(value))
        .ok_or_else(|| bridge_error("bridge-invalid-report", "nonce is missing or invalid"))?;
    let claimed_path = root.join("claimed").join(format!("{task_id}.json"));
    let task = read_bridge_task(&claimed_path)?;
    if task.task_id != task_id || task.nonce != nonce {
        return Err(bridge_error(
            "bridge-correlation-failed",
            "report does not match a claimed task",
        ));
    }
    require_claimed_worker(root, request, task_id, nonce)?;
    let report_name = request
        .report_name
        .as_deref()
        .filter(|value| valid_report_name(value))
        .ok_or_else(|| bridge_error("bridge-invalid-report", "reportName is invalid"))?;
    if task.intent == "investigate"
        && task
            .required_report_name
            .as_deref()
            .is_some_and(|expected| expected != report_name)
    {
        return Err(bridge_error(
            "bridge-invalid-report",
            "reportName does not match the task",
        ));
    }
    let source = request
        .report_path
        .as_deref()
        .filter(|value| !value.trim().is_empty() && value.len() <= 4096)
        .map(PathBuf::from)
        .ok_or_else(|| bridge_error("bridge-invalid-report", "reportPath is missing or invalid"))?;
    if let Some(download_dir) = task.report_download_dir.as_deref() {
        let allowed = fs::canonicalize(download_dir).map_err(|_| {
            bridge_error(
                "bridge-invalid-report-staging",
                "task download staging directory is unavailable",
            )
        })?;
        let canonical_source = fs::canonicalize(&source).map_err(|_| {
            bridge_error(
                "bridge-report-unreadable",
                "downloaded report is unavailable",
            )
        })?;
        if !canonical_source.starts_with(&allowed) || canonical_source == allowed {
            return Err(bridge_error(
                "bridge-report-outside-task-staging",
                "downloaded report is outside the task-bound staging directory",
            ));
        }
    }
    let metadata = fs::symlink_metadata(&source).map_err(|_| {
        bridge_error(
            "bridge-report-unreadable",
            "downloaded report is unavailable",
        )
    })?;
    let max_bytes = if report_name.to_ascii_lowercase().ends_with(".zip") {
        MAX_INVESTIGATE_BUNDLE_BYTES
    } else {
        MAX_INVESTIGATE_REPORT_BYTES
    };
    if !metadata.file_type().is_file() || metadata.len() > max_bytes {
        return Err(bridge_error(
            "bridge-invalid-report",
            "downloaded report is not a bounded regular file",
        ));
    }
    let body = fs::read(&source).map_err(|_| {
        bridge_error(
            "bridge-report-unreadable",
            "downloaded report could not be read",
        )
    })?;
    let body = resolve_staged_report_body(body, report_name, max_bytes)?;
    validate_generated_report_body(&body, report_name)?;
    let actual_sha = sha256_hex(&body);
    let destination = generated_report_path(root, task_id, report_name);
    write_bytes_atomic(&destination, &body)?;
    if task.report_download_dir.is_some() {
        let _ = fs::remove_file(&source);
    }
    Ok(json!({
        "accepted": true,
        "taskId": task_id,
        "reportName": report_name,
        "reportSha256": actual_sha,
        "declaredReportSha256": request.report_sha256.as_deref().filter(|value| valid_sha256(value)),
        "declaredSha256Matches": request.report_sha256.as_deref().filter(|value| valid_sha256(value)).map(|value| value == actual_sha),
        "reportPath": destination.to_string_lossy(),
    }))
}

fn trusted_generated_download_host(url: &reqwest::Url) -> bool {
    matches!(
        url.host_str(),
        Some("chatgpt.com") | Some("www.chatgpt.com")
    ) || url.host_str().is_some_and(|host| {
        host == "files.oaiusercontent.com"
            || host.ends_with(".files.oaiusercontent.com")
            || (host.starts_with("sdmnt")
                && host.ends_with(".oaiusercontent.com")
                && host
                    .strip_suffix(".oaiusercontent.com")
                    .is_some_and(|label| {
                        !label.is_empty()
                            && label
                                .bytes()
                                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                    }))
    })
}

fn valid_generated_download_url(raw: &str, report_name: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(raw) else {
        return false;
    };
    if url.scheme() != "https" || !trusted_generated_download_host(&url) {
        return false;
    }
    let host = url.host_str().unwrap_or_default();
    if host == "chatgpt.com" || host == "www.chatgpt.com" {
        if Regex::new(r"^/backend-api/conversation/[A-Za-z0-9-]+/interpreter/download$")
            .expect("static interpreter URL regex")
            .is_match(url.path())
        {
            return url
                .query_pairs()
                .find(|(key, _)| key == "sandbox_path")
                .is_some_and(|(_, value)| value == format!("/mnt/data/{report_name}"));
        }
        return Regex::new(r"^/backend-api/(?:files|estuary/content)(?:/|$)")
            .expect("static generated-file URL regex")
            .is_match(url.path());
    }
    if host.starts_with("sdmnt") && host.ends_with(".oaiusercontent.com") {
        return Regex::new(r"^/files/[A-Za-z0-9-]+/raw$")
            .expect("static generated-content URL regex")
            .is_match(url.path());
    }
    !url.path().is_empty() && url.query().is_some()
}

fn generated_report_pointer(body: &[u8], report_name: &str) -> Option<String> {
    if body.len() > 64 * 1024 {
        return None;
    }
    let payload: Value = serde_json::from_slice(body).ok()?;
    ["download_url", "url"]
        .into_iter()
        .find_map(|key| payload.get(key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty() && valid_generated_download_url(value, report_name))
        .map(str::to_owned)
}

fn generated_project_library_metadata(body: &[u8]) -> bool {
    if body.len() > 64 * 1024 {
        return false;
    }
    let Ok(payload) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    payload
        .get("file_id")
        .and_then(Value::as_str)
        .is_some_and(|value| value.starts_with("file_"))
        && payload
            .get("file_name")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
        && payload.get("mime_type").and_then(Value::as_str).is_some()
}

fn validate_generated_report_body(body: &[u8], report_name: &str) -> Result<(), HostError> {
    if report_name.to_ascii_lowercase().ends_with(".zip") && !body.starts_with(b"PK") {
        return Err(bridge_error(
            "bridge-invalid-report",
            "generated ZIP report did not contain ZIP bytes",
        ));
    }
    if report_name.to_ascii_lowercase().ends_with(".md") {
        std::str::from_utf8(body).map_err(|_| {
            bridge_error(
                "bridge-invalid-report",
                "generated Markdown report was not UTF-8 text",
            )
        })?;
        if generated_report_pointer(body, report_name).is_some() {
            return Err(bridge_error(
                "bridge-invalid-report",
                "generated Markdown report resolved to download metadata instead of report content",
            ));
        }
        if generated_project_library_metadata(body) {
            return Err(bridge_error(
                "bridge-invalid-report",
                "generated Markdown report resolved to project-library metadata instead of report content",
            ));
        }
    }
    Ok(())
}

fn fetch_staged_report_pointer(url: &str, max_bytes: u64) -> Result<Vec<u8>, HostError> {
    let mut attempts = generated_report_proxy_candidates()
        .into_iter()
        .map(Some)
        .collect::<Vec<_>>();
    attempts.push(None);
    let mut last_failure = "request";
    for proxy_url in attempts {
        let mut builder = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .timeout(Duration::from_secs(120))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 5 {
                    attempt.error("too many generated-report redirects")
                } else if trusted_generated_download_host(attempt.url()) {
                    attempt.follow()
                } else {
                    attempt.error("generated-report redirect left trusted hosts")
                }
            }));
        if let Some(proxy_url) = proxy_url.as_deref() {
            let proxy = reqwest::Proxy::all(proxy_url).map_err(|_| {
                bridge_error(
                    "bridge-report-download-failed",
                    "could not configure the local report proxy",
                )
            })?;
            builder = builder.proxy(proxy);
        } else {
            builder = builder.no_proxy();
        }
        let client = builder.build().map_err(|_| {
            bridge_error(
                "bridge-report-download-failed",
                "could not create the report downloader",
            )
        })?;
        match client.get(url).send() {
            Ok(mut response) => {
                if !response.status().is_success() {
                    last_failure = "http-status";
                    continue;
                }
                if response
                    .content_length()
                    .is_some_and(|length| length > max_bytes)
                {
                    return Err(bridge_error(
                        "bridge-invalid-report",
                        "generated report exceeded the task artifact size limit",
                    ));
                }
                let mut body = Vec::with_capacity(
                    response.content_length().unwrap_or(4096).min(max_bytes) as usize,
                );
                response
                    .by_ref()
                    .take(max_bytes + 1)
                    .read_to_end(&mut body)
                    .map_err(|_| {
                        bridge_error(
                            "bridge-report-download-failed",
                            "generated report body could not be read",
                        )
                    })?;
                if body.len() as u64 > max_bytes {
                    return Err(bridge_error(
                        "bridge-invalid-report",
                        "generated report exceeded the task artifact size limit",
                    ));
                }
                return Ok(body);
            }
            Err(error) => {
                last_failure = if error.is_timeout() {
                    "timeout"
                } else if error.is_connect() {
                    "connect-or-tls"
                } else if error.is_redirect() {
                    "redirect"
                } else {
                    "request"
                };
            }
        }
    }
    Err(bridge_error(
        "bridge-report-download-failed",
        format!("generated report request failed ({last_failure})"),
    ))
}

fn resolve_staged_report_body(
    mut body: Vec<u8>,
    report_name: &str,
    max_bytes: u64,
) -> Result<Vec<u8>, HostError> {
    let mut followed = Vec::new();
    for _ in 0..3 {
        let Some(pointer) = generated_report_pointer(&body, report_name) else {
            return Ok(body);
        };
        if followed.contains(&pointer) {
            return Err(bridge_error(
                "bridge-invalid-report",
                "generated report download metadata contained a pointer cycle",
            ));
        }
        followed.push(pointer.clone());
        body = fetch_staged_report_pointer(&pointer, max_bytes)?;
    }
    Err(bridge_error(
        "bridge-invalid-report",
        "generated report download metadata exceeded the pointer hop limit",
    ))
}

fn trusted_loopback_proxy(raw: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(raw) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https")
        && url.port().is_some()
        && url
            .host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1")
}

fn generated_report_proxy_candidates() -> Vec<String> {
    let mut candidates = Vec::new();
    for name in [
        "WEBAI_REPORT_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "HTTP_PROXY",
    ] {
        if let Ok(value) = env::var(name) {
            let value = value.trim().to_string();
            if trusted_loopback_proxy(&value) && !candidates.contains(&value) {
                candidates.push(value);
            }
        }
    }
    // Chrome on the owner's Windows workflow uses a loopback PAC. Native Messaging
    // children do not reliably inherit the shell proxy environment, so recognize the
    // local PAC/VPN ports only when they are actually listening. Authentication headers
    // never leave the machine through this fallback.
    for port in [19443u16, 18443u16, 7890u16] {
        let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
        if TcpStream::connect_timeout(&address, Duration::from_millis(150)).is_ok() {
            let value = format!("http://127.0.0.1:{port}");
            if !candidates.contains(&value) {
                candidates.push(value);
            }
        }
    }
    candidates
}

fn download_task_report(root: &Path, request: &HostRequest) -> Result<Value, HostError> {
    let task_id = request
        .task_id
        .as_deref()
        .filter(|value| valid_task_id(value))
        .ok_or_else(|| bridge_error("bridge-invalid-report", "taskId is missing or invalid"))?;
    let nonce = request
        .nonce
        .as_deref()
        .filter(|value| valid_nonce(value))
        .ok_or_else(|| bridge_error("bridge-invalid-report", "nonce is missing or invalid"))?;
    let claimed_path = root.join("claimed").join(format!("{task_id}.json"));
    let task = read_bridge_task(&claimed_path)?;
    if task.task_id != task_id || task.nonce != nonce {
        return Err(bridge_error(
            "bridge-correlation-failed",
            "artifact download does not match a claimed task",
        ));
    }
    require_claimed_worker(root, request, task_id, nonce)?;
    let report_name = request
        .report_name
        .as_deref()
        .filter(|value| valid_report_name(value))
        .ok_or_else(|| bridge_error("bridge-invalid-report", "reportName is invalid"))?;
    if task.intent == "investigate" && task.required_report_name.as_deref() != Some(report_name) {
        return Err(bridge_error(
            "bridge-invalid-report",
            "reportName does not match the claimed investigate task",
        ));
    }
    let report_url = request
        .report_url
        .as_deref()
        .filter(|value| {
            value.len() <= 16 * 1024 && valid_generated_download_url(value, report_name)
        })
        .ok_or_else(|| {
            bridge_error(
                "bridge-invalid-report-url",
                "generated report URL is missing or is not a trusted task-bound URL",
            )
        })?;
    let mut headers = reqwest::header::HeaderMap::new();
    let allowed_headers = [
        "accept",
        "authorization",
        "cookie",
        "oai-device-id",
        "referer",
        "user-agent",
        "x-csrf-token",
    ];
    let mut header_bytes = 0usize;
    for (name, value) in request.report_headers.as_ref().into_iter().flatten() {
        let normalized = name.to_ascii_lowercase();
        if !allowed_headers.contains(&normalized.as_str())
            || value.contains('\r')
            || value.contains('\n')
            || value.len() > 32 * 1024
        {
            continue;
        }
        header_bytes = header_bytes.saturating_add(normalized.len() + value.len());
        if header_bytes > 64 * 1024 {
            return Err(bridge_error(
                "bridge-invalid-report-headers",
                "generated report request headers exceeded the safety limit",
            ));
        }
        let Ok(header_name) = reqwest::header::HeaderName::from_bytes(normalized.as_bytes()) else {
            continue;
        };
        let Ok(header_value) = reqwest::header::HeaderValue::from_str(value) else {
            continue;
        };
        headers.insert(header_name, header_value);
    }
    let fetch_report = |url: &str,
                        request_headers: reqwest::header::HeaderMap|
     -> Result<reqwest::blocking::Response, HostError> {
        let mut attempts = generated_report_proxy_candidates()
            .into_iter()
            .map(Some)
            .collect::<Vec<_>>();
        attempts.push(None);
        let mut last_failure = "request";
        for proxy_url in attempts {
            let mut builder = reqwest::blocking::Client::builder()
                .connect_timeout(Duration::from_secs(20))
                .timeout(Duration::from_secs(120))
                .redirect(reqwest::redirect::Policy::custom(|attempt| {
                    if attempt.previous().len() >= 5 {
                        attempt.error("too many generated-report redirects")
                    } else if trusted_generated_download_host(attempt.url()) {
                        attempt.follow()
                    } else {
                        attempt.error("generated-report redirect left trusted hosts")
                    }
                }));
            if let Some(proxy_url) = proxy_url.as_deref() {
                let proxy = reqwest::Proxy::all(proxy_url).map_err(|_| {
                    bridge_error(
                        "bridge-report-download-failed",
                        "could not configure the local report proxy",
                    )
                })?;
                builder = builder.proxy(proxy);
            } else {
                builder = builder.no_proxy();
            }
            let client = builder.build().map_err(|_| {
                bridge_error(
                    "bridge-report-download-failed",
                    "could not create the report downloader",
                )
            })?;
            match client.get(url).headers(request_headers.clone()).send() {
                Ok(value) => return Ok(value),
                Err(error) => {
                    last_failure = if error.is_timeout() {
                        "timeout"
                    } else if error.is_connect() {
                        "connect-or-tls"
                    } else if error.is_redirect() {
                        "redirect"
                    } else if error.is_builder() {
                        "request-builder"
                    } else {
                        "request"
                    };
                }
            }
        }
        Err(bridge_error(
            "bridge-report-download-failed",
            format!("generated report request failed ({last_failure})"),
        ))
    };
    let mut response = fetch_report(report_url, headers.clone())?;
    if !response.status().is_success() {
        return Err(bridge_error(
            "bridge-report-download-failed",
            format!(
                "generated report returned HTTP {}",
                response.status().as_u16()
            ),
        ));
    }
    let max_bytes = if report_name.to_ascii_lowercase().ends_with(".zip") {
        MAX_INVESTIGATE_BUNDLE_BYTES
    } else {
        MAX_INVESTIGATE_REPORT_BYTES
    };
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes)
    {
        return Err(bridge_error(
            "bridge-invalid-report",
            "generated report exceeded the task artifact size limit",
        ));
    }
    let mut body =
        Vec::with_capacity(response.content_length().unwrap_or(4096).min(max_bytes) as usize);
    response
        .by_ref()
        .take(max_bytes + 1)
        .read_to_end(&mut body)
        .map_err(|_| {
            bridge_error(
                "bridge-report-download-failed",
                "generated report body could not be read",
            )
        })?;
    if body.len() as u64 > max_bytes {
        return Err(bridge_error(
            "bridge-invalid-report",
            "generated report exceeded the task artifact size limit",
        ));
    }
    if let Some(download_url) = generated_report_pointer(&body, report_name) {
        let mut signed_headers = headers.clone();
        let download_host = reqwest::Url::parse(&download_url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned));
        if !matches!(
            download_host.as_deref(),
            Some("chatgpt.com") | Some("www.chatgpt.com")
        ) {
            for name in ["authorization", "cookie", "x-csrf-token", "oai-device-id"] {
                signed_headers.remove(name);
            }
        }
        let mut linked_response = fetch_report(&download_url, signed_headers)?;
        if !linked_response.status().is_success() {
            return Err(bridge_error(
                "bridge-report-download-failed",
                format!(
                    "generated file content returned HTTP {}",
                    linked_response.status().as_u16()
                ),
            ));
        }
        if linked_response
            .content_length()
            .is_some_and(|length| length > max_bytes)
        {
            return Err(bridge_error(
                "bridge-invalid-report",
                "generated report exceeded the task artifact size limit",
            ));
        }
        body.clear();
        linked_response
            .by_ref()
            .take(max_bytes + 1)
            .read_to_end(&mut body)
            .map_err(|_| {
                bridge_error(
                    "bridge-report-download-failed",
                    "generated report body could not be read",
                )
            })?;
        if body.len() as u64 > max_bytes {
            return Err(bridge_error(
                "bridge-invalid-report",
                "generated report exceeded the task artifact size limit",
            ));
        }
    }
    validate_generated_report_body(&body, report_name)?;
    let actual_sha = sha256_hex(&body);
    if task
        .recovery_report_sha256
        .as_deref()
        .is_some_and(|expected| expected != actual_sha)
    {
        return Err(bridge_error(
            "bridge-report-hash-mismatch",
            "downloaded report did not match the expected recovery digest",
        ));
    }
    let destination = generated_report_path(root, task_id, report_name);
    write_bytes_atomic(&destination, &body)?;
    Ok(json!({
        "accepted": true,
        "taskId": task_id,
        "reportName": report_name,
        "reportSha256": actual_sha,
        "reportPath": destination.to_string_lossy(),
    }))
}

fn worker_from_request(request: &HostRequest) -> Result<&BridgeWorkerIdentity, HostError> {
    let worker = request.worker.as_ref().ok_or_else(|| {
        bridge_error(
            "bridge-worker-identity-required",
            "extension worker identity is required",
        )
    })?;
    if !valid_worker_id(&worker.worker_id)
        || !valid_profile_directory(&worker.profile_directory)
        || worker.extension_version.len() > 64
        || worker.surface_version.len() > 128
    {
        return Err(bridge_error(
            "bridge-worker-identity-invalid",
            "extension worker identity failed validation",
        ));
    }
    Ok(worker)
}

fn worker_contract_path(root: &Path) -> PathBuf {
    root.join("worker-contract.json")
}

fn worker_registry_root(root: &Path) -> PathBuf {
    root.join("workers")
}

fn worker_registry_dir(root: &Path, worker_id: &str) -> PathBuf {
    worker_registry_root(root).join(worker_id)
}

fn registered_worker_contract_path(root: &Path, worker_id: &str) -> PathBuf {
    worker_registry_dir(root, worker_id).join("contract.json")
}

fn registered_worker_heartbeat_path(root: &Path, worker_id: &str) -> PathBuf {
    worker_registry_dir(root, worker_id).join("heartbeat.json")
}

fn read_worker_contract(root: &Path) -> Result<BridgeWorkerContract, HostError> {
    let raw = fs::read(worker_contract_path(root)).map_err(|_| {
        bridge_error(
            "bridge-worker-not-enrolled",
            "no extension worker is enrolled; open the bridge popup in the required Chrome profile and enroll it",
        )
    })?;
    let contract: BridgeWorkerContract = serde_json::from_slice(&raw).map_err(|_| {
        bridge_error(
            "bridge-worker-contract-invalid",
            "extension worker contract JSON is invalid",
        )
    })?;
    if contract.schema_version != 1
        || !valid_worker_id(&contract.worker_id)
        || !valid_profile_directory(&contract.profile_directory)
    {
        return Err(bridge_error(
            "bridge-worker-contract-invalid",
            "extension worker contract failed validation",
        ));
    }
    Ok(contract)
}

fn read_registered_worker_contract(
    root: &Path,
    worker_id: &str,
) -> Result<BridgeWorkerContract, HostError> {
    let registry_path = registered_worker_contract_path(root, worker_id);
    let raw = match fs::read(&registry_path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let legacy = read_worker_contract(root)?;
            if legacy.worker_id == worker_id {
                return Ok(legacy);
            }
            return Err(bridge_error(
                "bridge-worker-not-enrolled",
                "this Chrome worker is not enrolled in the shared worker registry",
            ));
        }
        Err(_) => {
            return Err(bridge_error(
                "bridge-worker-contract-invalid",
                "the registered extension worker contract could not be read",
            ))
        }
    };
    let contract: BridgeWorkerContract = serde_json::from_slice(&raw).map_err(|_| {
        bridge_error(
            "bridge-worker-contract-invalid",
            "registered extension worker contract JSON is invalid",
        )
    })?;
    if contract.schema_version != 1
        || contract.worker_id != worker_id
        || !valid_worker_id(&contract.worker_id)
        || !valid_profile_directory(&contract.profile_directory)
    {
        return Err(bridge_error(
            "bridge-worker-contract-invalid",
            "registered extension worker contract failed validation",
        ));
    }
    Ok(contract)
}

fn require_enrolled_worker<'a>(
    root: &Path,
    request: &'a HostRequest,
) -> Result<&'a BridgeWorkerIdentity, HostError> {
    let worker = worker_from_request(request)?;
    let contract = read_registered_worker_contract(root, &worker.worker_id)?;
    if worker.worker_id != contract.worker_id
        || worker.profile_directory != contract.profile_directory
    {
        return Err(bridge_error(
            "bridge-worker-mismatch",
            format!(
                "this Chrome worker is not enrolled (required profile directory: {})",
                contract.profile_directory
            ),
        ));
    }
    Ok(worker)
}

fn record_worker_heartbeat(root: &Path, worker: &BridgeWorkerIdentity) -> Result<(), HostError> {
    let path = registered_worker_heartbeat_path(root, &worker.worker_id);
    let observed_at = bridge_timestamp();
    let observed_at_millis = observed_at.parse::<u128>().unwrap_or_default();
    if let Ok(raw) = fs::read(&path) {
        if let Ok(existing) = serde_json::from_slice::<Value>(&raw) {
            if existing["workerId"] == worker.worker_id
                && existing["profileDirectory"] == worker.profile_directory
                && existing["extensionVersion"] == worker.extension_version
                && existing["surfaceVersion"] == worker.surface_version
                && existing["observedAt"]
                    .as_str()
                    .and_then(|value| value.parse::<u128>().ok())
                    .is_some_and(|previous| observed_at_millis.saturating_sub(previous) < 5_000)
            {
                // The per-worker heartbeat can be rate-limited, but the root
                // pointer may have been replaced or deliberately made stale by
                // a health checker.  Keep the public pointer coherent even when
                // no new per-worker timestamp is necessary.
                if read_worker_contract(root)
                    .is_ok_and(|contract| contract.worker_id == worker.worker_id)
                {
                    write_json_atomic(&root.join("worker-heartbeat.json"), &existing)?;
                }
                return Ok(());
            }
        }
    }
    let heartbeat = json!({
        "schemaVersion": 1,
        "workerId": worker.worker_id,
        "profileDirectory": worker.profile_directory,
        "extensionVersion": worker.extension_version,
        "surfaceVersion": worker.surface_version,
        "observedAt": observed_at,
    });
    write_json_atomic(&path, &heartbeat)?;
    if read_worker_contract(root).is_ok_and(|contract| contract.worker_id == worker.worker_id) {
        write_json_atomic(&root.join("worker-heartbeat.json"), &heartbeat)?;
    }
    Ok(())
}

fn record_worker_rate_limit(root: &Path, worker: &BridgeWorkerIdentity) -> Result<(), HostError> {
    let path = worker_registry_dir(root, &worker.worker_id).join("cooldown.json");
    let previous = fs::read(&path)
        .ok()
        .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok());
    let streak = previous
        .as_ref()
        .and_then(|value| value.get("streak"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .saturating_add(1)
        .min(16);
    let now_ms = bridge_timestamp().parse::<u64>().unwrap_or_default();
    let multiplier = 1_u64 << streak.saturating_sub(1).min(10);
    let cooldown_ms = 5_u64
        .saturating_mul(60_000)
        .saturating_mul(multiplier)
        .min(2 * 60 * 60 * 1_000);
    write_json_atomic(
        &path,
        &json!({
            "schemaVersion": 1,
            "workerId": worker.worker_id,
            "profileDirectory": worker.profile_directory,
            "streak": streak,
            "lastRateLimitAtMs": now_ms,
            "avoidUntilMs": now_ms.saturating_add(cooldown_ms),
            "reason": "account-rate-limited",
        }),
    )
}

fn enroll_extension_worker(root: &Path, request: &HostRequest) -> Result<Value, HostError> {
    let worker = worker_from_request(request)?;
    let registry_path = registered_worker_contract_path(root, &worker.worker_id);
    if registry_path.exists() {
        let existing = read_registered_worker_contract(root, &worker.worker_id)?;
        if existing.profile_directory != worker.profile_directory {
            return Err(bridge_error(
                "bridge-worker-already-enrolled",
                "this worker id is already enrolled for a different Chrome profile",
            ));
        }
        return Ok(json!({
            "enrolled": true,
            "alreadyEnrolled": true,
            "workerId": existing.worker_id,
            "profileDirectory": existing.profile_directory,
            "contractPath": registry_path.to_string_lossy(),
        }));
    }
    let contract = BridgeWorkerContract {
        schema_version: 1,
        worker_id: worker.worker_id.clone(),
        profile_directory: worker.profile_directory.clone(),
        enrolled_at: bridge_timestamp(),
    };
    write_json_atomic(&registry_path, &json!(contract))?;
    if !worker_contract_path(root).exists() {
        write_json_atomic(
            worker_contract_path(root).as_path(),
            &json!({
                "schemaVersion": 1,
                "workerId": worker.worker_id,
                "profileDirectory": worker.profile_directory,
                "enrolledAt": bridge_timestamp(),
            }),
        )?;
    }
    Ok(json!({
        "enrolled": true,
        "workerId": worker.worker_id,
        "profileDirectory": worker.profile_directory,
        "contractPath": registry_path.to_string_lossy(),
    }))
}

fn record_bridge_status(root: &Path, request: &HostRequest) -> Result<Value, HostError> {
    let worker = require_enrolled_worker(root, request)?;
    let state = request
        .bridge_state
        .as_ref()
        .ok_or_else(|| bridge_error("bridge-status-missing", "bridgeState is required"))?;
    let encoded = serde_json::to_vec(state)
        .map_err(|_| bridge_error("bridge-status-invalid", "bridgeState is not serializable"))?;
    if encoded.len() > 64 * 1024 {
        return Err(bridge_error(
            "bridge-status-too-large",
            "bridgeState exceeds 64 KiB",
        ));
    }
    let path = root
        .join("workers")
        .join(&worker.worker_id)
        .join("bridge-status.json");
    write_json_atomic(
        &path,
        &json!({
            "schemaVersion": 1,
            "workerId": worker.worker_id,
            "profileDirectory": worker.profile_directory,
            "extensionVersion": worker.extension_version,
            "observedAt": bridge_timestamp(),
            "state": state,
        }),
    )?;
    Ok(json!({ "recorded": true }))
}

fn poll_extension_task(root: &Path, request: &HostRequest) -> Result<Value, HostError> {
    let worker = require_enrolled_worker(root, request)?.clone();
    if request.active_task_ids.len() > MAX_ACTIVE_EXTENSION_TASK_IDS
        || request
            .active_task_ids
            .iter()
            .any(|task_id| !valid_task_id(task_id))
    {
        return Err(bridge_error(
            "bridge-active-task-ids-invalid",
            "activeTaskIds must contain at most 10 valid task ids",
        ));
    }
    record_worker_heartbeat(root, &worker)?;
    let pending_dir = root.join("pending");
    let claimed_dir = root.join("claimed");
    let claims_dir = root.join("claims");
    fs::create_dir_all(&pending_dir)
        .and_then(|_| fs::create_dir_all(&claimed_dir))
        .and_then(|_| fs::create_dir_all(&claims_dir))
        .map_err(|_| {
            bridge_error(
                "bridge-io-error",
                "could not create extension bridge directories",
            )
        })?;
    // Recover an orphaned in-flight claim before accepting fresh work. The
    // extension reports the claims still present in its live in-memory pool;
    // those must be skipped so another free pool slot can receive fresh work.
    // After MV3 suspension the active list is empty, making every still-live
    // task eligible for same-worker claim recovery. The extension decides from
    // its durable submission ledger whether that means read-only monitoring or
    // resuming the pre-submit path.
    let mut claimed = fs::read_dir(&claimed_dir)
        .map_err(|_| bridge_error("bridge-io-error", "could not list claimed extension tasks"))?
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .collect::<Vec<_>>();
    // Prefer the most recent live claim.  A profile can retain several
    // abandoned-but-not-yet-expired claims; recovering the oldest first would
    // starve the current task behind historical work.
    claimed.sort_by_key(|entry| {
        std::cmp::Reverse(entry.metadata().and_then(|meta| meta.modified()).ok())
    });
    for entry in claimed {
        // Most bridge roots retain a long history of terminal-era claims.  Do
        // an inexpensive metadata filter before deserializing any payload so
        // that history cannot turn every heartbeat into a multi-second scan.
        let recent_enough = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age <= Duration::from_secs(24 * 60 * 60));
        if !recent_enough {
            continue;
        }
        // The bridge root is durable and can contain old claims from earlier
        // protocol revisions.  A malformed or obsolete claim must never block
        // the currently enrolled worker from recovering its own valid task.
        let mut task = match read_bridge_task(&entry.path()) {
            Ok(task) => task,
            Err(_) => continue,
        };
        // A completion receipt is terminal authority even if historical
        // cleanup left the old claimed payload behind.  Never resurrect a
        // rejected Pro turn (or any other terminal task) into the active pool.
        if root
            .join("completed")
            .join(format!("{}.json", task.task_id))
            .exists()
        {
            continue;
        }
        // Do not resurrect historical claims merely because they were created
        // by the same profile.  The claim mtime is the durable start boundary;
        // only a claim still inside its declared task window (plus a small
        // completion grace) is eligible for post-suspension monitoring.
        let live_claim = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| {
                age <= Duration::from_secs(task.timeout_seconds.saturating_add(300))
            });
        if !live_claim {
            continue;
        }
        if task.required_worker_id != worker.worker_id
            || task.required_profile_directory != worker.profile_directory
        {
            continue;
        }
        if request
            .active_task_ids
            .iter()
            .any(|task_id| task_id == &task.task_id)
        {
            continue;
        }
        let receipt: Value = serde_json::from_slice(
            &fs::read(claims_dir.join(format!("{}.json", task.task_id))).map_err(|_| {
                bridge_error(
                    "bridge-claim-missing",
                    "claimed extension task has no claim receipt",
                )
            })?,
        )
        .map_err(|_| {
            bridge_error(
                "bridge-claim-invalid",
                "claimed extension task receipt is invalid",
            )
        })?;
        if receipt.get("nonce").and_then(Value::as_str) != Some(task.nonce.as_str())
            || receipt.get("workerId").and_then(Value::as_str) != Some(worker.worker_id.as_str())
            || receipt.get("profileDirectory").and_then(Value::as_str)
                != Some(worker.profile_directory.as_str())
        {
            continue;
        }
        task.claim_recovery = true;
        return Ok(json!({ "task": task, "claim": receipt, "recovered": true }));
    }
    let mut candidates = fs::read_dir(&pending_dir)
        .map_err(|_| bridge_error("bridge-io-error", "could not list pending extension tasks"))?
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .collect::<Vec<_>>();
    candidates.sort_by_key(|entry| entry.metadata().and_then(|meta| meta.modified()).ok());

    for entry in candidates {
        let source = entry.path();
        let task = read_bridge_task(&source)?;
        if task.required_worker_id != worker.worker_id
            || task.required_profile_directory != worker.profile_directory
        {
            continue;
        }
        let destination = claimed_dir.join(format!("{}.json", task.task_id));
        match fs::rename(&source, &destination) {
            Ok(()) => {
                let receipt_path = claims_dir.join(format!("{}.json", task.task_id));
                let receipt = json!({
                    "schemaVersion": 1,
                    "taskId": task.task_id,
                    "nonce": task.nonce,
                    "workerId": worker.worker_id,
                    "profileDirectory": worker.profile_directory,
                    "extensionVersion": worker.extension_version,
                    "surfaceVersion": worker.surface_version,
                    "claimedAt": bridge_timestamp(),
                });
                if let Err(error) = write_json_atomic(&receipt_path, &receipt) {
                    let _ = fs::rename(&destination, &source);
                    return Err(error);
                }
                return Ok(json!({ "task": task, "claim": receipt }));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                return Err(bridge_error(
                    "bridge-claim-failed",
                    "could not atomically claim the extension task",
                ))
            }
        }
    }
    Ok(json!({ "task": Value::Null }))
}

// A long-running browser task must be able to prove that its already-bound worker is
// still alive without polling for (and accidentally claiming) another task.
fn heartbeat_extension_worker(root: &Path, request: &HostRequest) -> Result<Value, HostError> {
    let worker = require_enrolled_worker(root, request)?.clone();
    record_worker_heartbeat(root, &worker)?;
    Ok(json!({ "worker": worker }))
}

fn require_claimed_worker(
    root: &Path,
    request: &HostRequest,
    task_id: &str,
    nonce: &str,
) -> Result<BridgeWorkerIdentity, HostError> {
    let worker = require_enrolled_worker(root, request)?.clone();
    let raw = fs::read(root.join("claims").join(format!("{task_id}.json"))).map_err(|_| {
        bridge_error(
            "bridge-claim-missing",
            "extension task claim receipt is missing",
        )
    })?;
    let receipt: Value = serde_json::from_slice(&raw).map_err(|_| {
        bridge_error(
            "bridge-claim-invalid",
            "extension task claim receipt is invalid",
        )
    })?;
    if receipt.get("taskId").and_then(Value::as_str) != Some(task_id)
        || receipt.get("nonce").and_then(Value::as_str) != Some(nonce)
        || receipt.get("workerId").and_then(Value::as_str) != Some(worker.worker_id.as_str())
        || receipt.get("profileDirectory").and_then(Value::as_str)
            != Some(worker.profile_directory.as_str())
    {
        return Err(bridge_error(
            "bridge-claim-invalid",
            "extension task claim receipt does not match this worker",
        ));
    }
    Ok(worker)
}

fn record_extension_task_progress(root: &Path, request: &HostRequest) -> Result<Value, HostError> {
    let task_id = request
        .task_id
        .as_deref()
        .filter(|value| valid_task_id(value))
        .ok_or_else(|| bridge_error("bridge-progress-invalid", "taskId is missing or invalid"))?;
    let nonce = request
        .nonce
        .as_deref()
        .filter(|value| valid_nonce(value))
        .ok_or_else(|| bridge_error("bridge-progress-invalid", "nonce is missing or invalid"))?;
    let claimed_path = root.join("claimed").join(format!("{task_id}.json"));
    let task = read_bridge_task(&claimed_path)?;
    if task.task_id != task_id || task.nonce != nonce {
        return Err(bridge_error(
            "bridge-correlation-failed",
            "extension progress does not match the claimed task",
        ));
    }
    let worker = require_claimed_worker(root, request, task_id, nonce)?;
    let phase = request
        .progress_phase
        .as_deref()
        .filter(|value| matches!(*value, "submitted" | "conversation_bound"))
        .ok_or_else(|| {
            bridge_error(
                "bridge-progress-invalid",
                "progressPhase must be submitted or conversation_bound",
            )
        })?;
    let prompt_sha256 = request
        .prompt_sha256
        .as_deref()
        .filter(|value| valid_sha256(value))
        .ok_or_else(|| {
            bridge_error(
                "bridge-progress-invalid",
                "promptSha256 is missing or invalid",
            )
        })?;
    let user_turn_id = request
        .user_turn_id
        .as_deref()
        .filter(|value| valid_user_turn_id(value))
        .ok_or_else(|| {
            bridge_error(
                "bridge-progress-invalid",
                "userTurnId is missing or invalid",
            )
        })?;
    let conversation_url = request
        .conversation_url
        .as_deref()
        .filter(|value| !value.is_empty() && value.len() <= 2048);
    if phase == "conversation_bound"
        && !conversation_url.is_some_and(valid_chatgpt_conversation_url)
    {
        return Err(bridge_error(
            "bridge-progress-invalid",
            "conversation_bound requires a canonical ChatGPT conversation URL",
        ));
    }

    let progress_path = root.join("progress").join(format!("{task_id}.json"));
    if let Ok(raw) = fs::read(&progress_path) {
        let prior: Value = serde_json::from_slice(&raw).map_err(|_| {
            bridge_error(
                "bridge-progress-invalid",
                "existing extension progress receipt is invalid",
            )
        })?;
        if prior.get("taskId").and_then(Value::as_str) != Some(task_id)
            || prior.get("nonce").and_then(Value::as_str) != Some(nonce)
            || prior.get("promptSha256").and_then(Value::as_str) != Some(prompt_sha256)
            || prior.get("userTurnId").and_then(Value::as_str) != Some(user_turn_id)
        {
            return Err(bridge_error(
                "bridge-progress-conflict",
                "extension progress receipt conflicts with the durable task identity",
            ));
        }
        let prior_phase = prior.get("phase").and_then(Value::as_str).unwrap_or("");
        let prior_rank = if prior_phase == "conversation_bound" {
            2
        } else if prior_phase == "submitted" {
            1
        } else {
            0
        };
        let next_rank = if phase == "conversation_bound" { 2 } else { 1 };
        if next_rank < prior_rank {
            return Ok(json!({ "progress": prior, "outcome": "already-advanced" }));
        }
        if next_rank == prior_rank {
            let prior_url = prior
                .get("conversationUrl")
                .and_then(Value::as_str)
                .unwrap_or("");
            let next_url = conversation_url.unwrap_or("");
            if !next_url.is_empty() && !prior_url.is_empty() && next_url != prior_url {
                return Err(bridge_error(
                    "bridge-progress-conflict",
                    "extension progress receipt changed conversation identity within one phase",
                ));
            }
            return Ok(json!({ "progress": prior, "outcome": "idempotent" }));
        }
    }

    let receipt = json!({
        "schemaVersion": 1,
        "taskId": task_id,
        "nonce": nonce,
        "phase": phase,
        "promptSha256": prompt_sha256,
        "userTurnId": user_turn_id,
        "conversationUrl": conversation_url.unwrap_or(""),
        "capturedAt": request.captured_at.as_deref().unwrap_or(""),
        "workerId": worker.worker_id,
        "profileDirectory": worker.profile_directory,
    });
    write_json_atomic(&progress_path, &receipt)?;
    Ok(json!({ "progress": receipt, "outcome": "recorded" }))
}

fn bounded_optional(value: &Option<String>, max: usize) -> Result<Option<String>, HostError> {
    match value {
        Some(value) if value.len() > max => Err(bridge_error(
            "bridge-response-too-large",
            "extension task response field exceeded its size limit",
        )),
        Some(value) => Ok(Some(value.clone())),
        None => Ok(None),
    }
}

fn write_json_atomic(path: &Path, value: &Value) -> Result<(), HostError> {
    let parent = path
        .parent()
        .ok_or_else(|| bridge_error("bridge-io-error", "bridge response path has no parent"))?;
    fs::create_dir_all(parent).map_err(|_| {
        bridge_error(
            "bridge-io-error",
            "could not create bridge response directory",
        )
    })?;
    let temp = parent.join(format!(
        ".response-{}-{}.tmp",
        process::id(),
        path.file_name().unwrap_or_default().to_string_lossy()
    ));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp)
        .map_err(|_| {
            bridge_error(
                "bridge-io-error",
                "could not create temporary bridge response",
            )
        })?;
    serde_json::to_writer_pretty(&mut file, value)
        .and_then(|_| file.write_all(b"\n").map_err(serde_json::Error::io))
        .map_err(|_| bridge_error("bridge-io-error", "could not write bridge response"))?;
    file.flush()
        .map_err(|_| bridge_error("bridge-io-error", "could not flush bridge response"))?;
    fs::rename(&temp, path).map_err(|_| {
        bridge_error(
            "bridge-io-error",
            "could not publish bridge response atomically",
        )
    })
}

fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<(), HostError> {
    let parent = path
        .parent()
        .ok_or_else(|| bridge_error("bridge-io-error", "snapshot path has no parent"))?;
    fs::create_dir_all(parent)
        .map_err(|_| bridge_error("bridge-io-error", "could not create snapshot directory"))?;
    let temp = parent.join(format!(
        ".snapshot-{}-{}.tmp",
        process::id(),
        path.file_name().unwrap_or_default().to_string_lossy()
    ));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp)
        .map_err(|_| bridge_error("bridge-io-error", "could not create temporary snapshot"))?;
    file.write_all(bytes)
        .and_then(|_| file.flush())
        .map_err(|_| bridge_error("bridge-io-error", "could not write snapshot"))?;
    fs::rename(&temp, path)
        .map_err(|_| bridge_error("bridge-io-error", "could not publish snapshot atomically"))
}

fn save_task_snapshot(root: &Path, request: &HostRequest) -> Result<Value, HostError> {
    let task_id = request
        .task_id
        .as_deref()
        .filter(|value| valid_task_id(value))
        .ok_or_else(|| bridge_error("bridge-invalid-snapshot", "taskId is missing or invalid"))?;
    let nonce = request
        .nonce
        .as_deref()
        .filter(|value| valid_nonce(value))
        .ok_or_else(|| bridge_error("bridge-invalid-snapshot", "nonce is missing or invalid"))?;
    let snapshot_id = request
        .request_id
        .as_deref()
        .filter(|value| valid_nonce(value))
        .ok_or_else(|| {
            bridge_error("bridge-invalid-snapshot", "requestId is missing or invalid")
        })?;
    let phase = request
        .snapshot_phase
        .as_deref()
        .filter(|value| {
            matches!(
                *value,
                "post-submit"
                    | "completed"
                    | "error"
                    | "progress"
                    | "recovery-progress"
                    | "recovered-completed"
                    | "pre-submit-progress"
                    | "submit-planned"
                    | "thinking-stalled"
                    | "project-route-failed"
            )
        })
        .ok_or_else(|| bridge_error("bridge-invalid-snapshot", "snapshotPhase is invalid"))?;
    let claimed_path = root.join("claimed").join(format!("{task_id}.json"));
    let task = read_bridge_task(&claimed_path)?;
    if task.task_id != task_id || task.nonce != nonce {
        return Err(bridge_error(
            "bridge-correlation-failed",
            "snapshot does not match the claimed task",
        ));
    }
    require_claimed_worker(root, request, task_id, nonce)?;
    let encoded = request
        .screenshot_base64
        .as_deref()
        .filter(|value| !value.is_empty() && value.len() <= MAX_SCREENSHOT_BASE64_BYTES)
        .ok_or_else(|| {
            bridge_error(
                "bridge-snapshot-too-large",
                "screenshot is missing or too large",
            )
        })?;
    let screenshot = BASE64_STANDARD
        .decode(encoded)
        .map_err(|_| bridge_error("bridge-invalid-snapshot", "screenshot is not valid base64"))?;
    if screenshot.len() < 4 || screenshot.len() > MAX_SCREENSHOT_BASE64_BYTES {
        return Err(bridge_error(
            "bridge-snapshot-too-large",
            "decoded screenshot is outside the size limit",
        ));
    }
    let page_state = request.page_state.clone().unwrap_or(Value::Null);
    if serde_json::to_vec(&page_state)
        .map_err(|_| bridge_error("bridge-invalid-snapshot", "pageState is invalid"))?
        .len()
        > MAX_SNAPSHOT_STATE_BYTES
    {
        return Err(bridge_error(
            "bridge-snapshot-too-large",
            "pageState is too large",
        ));
    }

    let diagnostics = root.join("diagnostics");
    let stem = format!("{task_id}-{phase}-{snapshot_id}");
    let image_path = diagnostics.join(format!("{stem}.jpg"));
    let metadata_path = diagnostics.join(format!("{stem}.json"));
    write_bytes_atomic(&image_path, &screenshot)?;
    let metadata = json!({
        "schemaVersion": 1,
        "taskId": task_id,
        "nonce": nonce,
        "phase": phase,
        "capturedAt": bounded_optional(&request.captured_at, 128)?,
        "pageUrl": bounded_optional(&request.page_url, 2048)?,
        "pageTitle": bounded_optional(&request.page_title, 512)?,
        "pageState": page_state,
        "imagePath": image_path.to_string_lossy(),
    });
    write_json_atomic(&metadata_path, &metadata)?;
    Ok(json!({
        "accepted": true,
        "taskId": task_id,
        "phase": phase,
        "imagePath": image_path.to_string_lossy(),
        "metadataPath": metadata_path.to_string_lossy(),
    }))
}

fn validated_required_app_binding(
    task: &BridgeTask,
    request: &HostRequest,
    task_ok: bool,
) -> Result<Option<Value>, HostError> {
    let Some(required_app) = task.required_app.as_deref() else {
        return Ok(None);
    };
    if !task_ok {
        return Ok(None);
    }
    let required_app = required_app.trim();
    if required_app.is_empty()
        || required_app.len() > 128
        || required_app.chars().any(char::is_control)
    {
        return Err(bridge_error(
            "bridge-invalid-task",
            "the bridge task requested an invalid Developer Mode App name",
        ));
    }
    let binding = request.app_binding.as_ref().ok_or_else(|| {
        bridge_error(
            "bridge-required-app-binding-missing",
            "a successful required-App task requires a bounded App binding record",
        )
    })?;
    let object = binding.as_object().ok_or_else(|| {
        bridge_error(
            "bridge-required-app-binding-invalid",
            "the App binding record must be an object",
        )
    })?;
    let exact_string_array = |name: &str| -> bool {
        object
            .get(name)
            .and_then(Value::as_array)
            .is_some_and(|values| values.len() == 1 && values[0].as_str() == Some(required_app))
    };
    let assistant_turn_id = request
        .assistant_turn_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            bridge_error(
                "bridge-required-app-binding-invalid",
                "the required App binding requires an assistant turn id",
            )
        })?;
    let digest = object
        .get("selectionEvidenceSha256")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let valid = object.get("schemaVersion").and_then(Value::as_u64) == Some(1)
        && object.get("requiredApp").and_then(Value::as_str) == Some(required_app)
        && exact_string_array("requestedApps")
        && exact_string_array("selectedApps")
        && object.get("selectionVerified").and_then(Value::as_bool) == Some(true)
        && valid_sha256(digest)
        && object.get("assistantTurnId").and_then(Value::as_str) == Some(assistant_turn_id);
    if !valid {
        return Err(bridge_error(
            "bridge-required-app-binding-invalid",
            "the App binding did not exactly prove the requested App for the reported assistant turn",
        ));
    }
    Ok(Some(json!({
        "schemaVersion": 1,
        "requiredApp": required_app,
        "requestedApps": [required_app],
        "selectedApps": [required_app],
        "selectionVerified": true,
        "selectionEvidenceSha256": digest,
        "assistantTurnId": assistant_turn_id,
    })))
}

fn complete_extension_task(root: &Path, request: &HostRequest) -> Result<Value, HostError> {
    let task_id = request
        .task_id
        .as_deref()
        .filter(|value| valid_task_id(value))
        .ok_or_else(|| bridge_error("bridge-invalid-response", "taskId is missing or invalid"))?;
    let nonce = request
        .nonce
        .as_deref()
        .filter(|value| valid_nonce(value))
        .ok_or_else(|| bridge_error("bridge-invalid-response", "nonce is missing or invalid"))?;
    let claimed_path = root.join("claimed").join(format!("{task_id}.json"));
    let task = read_bridge_task(&claimed_path)?;
    if task.task_id != task_id || task.nonce != nonce {
        return Err(bridge_error(
            "bridge-correlation-failed",
            "extension response does not match the claimed task",
        ));
    }
    let worker = require_claimed_worker(root, request, task_id, nonce)?;
    let task_ok = request
        .task_ok
        .ok_or_else(|| bridge_error("bridge-invalid-response", "taskOk is required"))?;
    let submitted = request
        .submitted
        .ok_or_else(|| bridge_error("bridge-invalid-response", "submitted is required"))?;
    let answer = bounded_optional(&request.answer, MAX_ANSWER_CHARS)?;
    if task_ok
        && answer
            .as_deref()
            .is_none_or(|value| value.trim().is_empty())
    {
        return Err(bridge_error(
            "bridge-invalid-response",
            "a successful extension response requires a non-empty answer",
        ));
    }
    let staged_report = if task_ok && task.intent == "investigate" {
        let path = task_report_path(root, &task)?;
        match fs::read(&path) {
            Ok(body) => {
                let name = task.required_report_name.clone().ok_or_else(|| {
                    bridge_error("bridge-invalid-task", "investigate report name is missing")
                })?;
                Some((path, name, sha256_hex(&body)))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(_) => {
                return Err(bridge_error(
                    "bridge-report-unreadable",
                    "the staged investigate report could not be read",
                ));
            }
        }
    } else {
        None
    };
    let artifact_status = if staged_report.is_some() {
        "downloaded".to_string()
    } else if task.intent == "investigate" {
        request
            .artifact_status
            .as_deref()
            .filter(|value| matches!(*value, "unavailable" | "hash_failed"))
            .unwrap_or("unavailable")
            .to_string()
    } else {
        "unavailable".to_string()
    };
    let provenance = request
        .provenance
        .as_deref()
        .filter(|value| {
            matches!(
                *value,
                "pro_verified" | "xhigh_verified" | "unverified" | "mismatch"
            )
        })
        .unwrap_or("unverified");
    if request.generated_artifacts.len() > 8 {
        return Err(bridge_error(
            "bridge-invalid-response",
            "too many generated artifacts",
        ));
    }
    let mut generated_artifacts = Vec::new();
    let mut generated_names = std::collections::BTreeSet::new();
    for record in &request.generated_artifacts {
        let name = record
            .get("reportName")
            .and_then(Value::as_str)
            .filter(|value| valid_report_name(value))
            .ok_or_else(|| {
                bridge_error(
                    "bridge-invalid-response",
                    "generated artifact name is invalid",
                )
            })?;
        if !generated_names.insert(name.to_ascii_lowercase()) {
            return Err(bridge_error(
                "bridge-invalid-response",
                "generated artifact names are not unique",
            ));
        }
        let declared_path = record
            .get("reportPath")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                bridge_error(
                    "bridge-invalid-response",
                    "generated artifact path is missing",
                )
            })?;
        let expected_path = generated_report_path(root, task_id, name);
        let actual_path = fs::canonicalize(declared_path).map_err(|_| {
            bridge_error(
                "bridge-report-unreadable",
                "generated artifact is unavailable",
            )
        })?;
        let expected_path = fs::canonicalize(&expected_path).map_err(|_| {
            bridge_error(
                "bridge-report-unreadable",
                "generated artifact was not staged",
            )
        })?;
        if actual_path != expected_path {
            return Err(bridge_error(
                "bridge-report-outside-task-staging",
                "generated artifact path is not task-bound",
            ));
        }
        let body = fs::read(&actual_path).map_err(|_| {
            bridge_error(
                "bridge-report-unreadable",
                "generated artifact could not be read",
            )
        })?;
        validate_generated_report_body(&body, name)?;
        let actual_sha = sha256_hex(&body);
        if record
            .get("reportSha256")
            .and_then(Value::as_str)
            .is_some_and(|value| value != actual_sha)
        {
            return Err(bridge_error(
                "bridge-invalid-report",
                "generated artifact hash changed",
            ));
        }
        generated_artifacts.push(json!({
            "reportName": name,
            "reportPath": expected_path.to_string_lossy(),
            "reportSha256": actual_sha,
            "size": body.len(),
        }));
    }
    let app_binding = validated_required_app_binding(&task, request, task_ok)?;
    let response = json!({
        "schemaVersion": 1,
        "taskId": task_id,
        "nonce": nonce,
        "ok": task_ok,
        "submitted": submitted,
        "answer": answer,
        "modelText": bounded_optional(&request.model_text, 256)?,
        "conversationUrl": bounded_optional(&request.conversation_url, 2048)?,
        "conversationTitle": bounded_optional(&request.conversation_title, 512)?,
        "assistantTurnId": bounded_optional(&request.assistant_turn_id, 256)?,
        "appBinding": app_binding,
        "tabId": request.tab_id,
        "tabNonce": bounded_optional(&request.tab_nonce, 128)?,
        "activityVerified": request.activity_verified,
        "activityLabel": bounded_optional(&request.activity_label, 256)?,
        "activityDurationSeconds": request.activity_duration_seconds,
        "researchResult": if task_ok { "complete" } else { "incomplete" },
        "provenance": provenance,
        "artifactStatus": artifact_status,
        "artifactWarning": bounded_optional(&request.artifact_warning, 2048)?,
        "conversationVerified": request.conversation_verified,
        "conversationVerificationLabel": bounded_optional(&request.conversation_verification_label, 256)?,
        "requestedModelProfile": bounded_optional(&request.requested_model_profile, 128)?,
        "effectiveModelProfile": bounded_optional(&request.effective_model_profile, 128)?,
        "modelFallback": request.model_fallback,
        "modelFallbackReason": bounded_optional(&request.model_fallback_reason, 256)?,
        "routeRetryCount": request.route_retry_count,
        "routeDiagnosticLabel": bounded_optional(&request.route_diagnostic_label, 1024)?,
        "reportPath": staged_report.as_ref().map(|value| value.0.to_string_lossy().to_string()),
        "reportName": staged_report.as_ref().map(|value| value.1.clone()),
        "reportSha256": staged_report.as_ref().map(|value| value.2.clone()),
        "generatedArtifacts": generated_artifacts,
        "surfaceVersion": bounded_optional(&request.surface_version, 128)?,
        "workerId": worker.worker_id,
        "profileDirectory": worker.profile_directory,
        "extensionVersion": worker.extension_version,
        "errorKind": bounded_optional(&request.error_kind, 128)?,
        "error": bounded_optional(&request.task_error, 4096)?,
    });
    if !task_ok && request.error_kind.as_deref() == Some("account-rate-limited") {
        record_worker_rate_limit(root, &worker)?;
    }
    let completed_path = root.join("completed").join(format!("{task_id}.json"));
    write_json_atomic(&completed_path, &response)?;
    Ok(json!({ "accepted": true, "taskId": task_id }))
}

fn read_frame<R: Read>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut length = [0_u8; 4];
    match reader.read(&mut length[..1])? {
        0 => return Ok(None),
        1 => reader.read_exact(&mut length[1..])?,
        _ => unreachable!("single-byte read returned more than one byte"),
    }
    let length = u32::from_ne_bytes(length) as usize;
    if length == 0 || length > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("native message length {length} is outside 1..={MAX_FRAME_BYTES}"),
        ));
    }
    let mut payload = vec![0_u8; length];
    reader.read_exact(&mut payload)?;
    Ok(Some(payload))
}

fn write_frame<W: Write>(writer: &mut W, payload: &[u8]) -> io::Result<()> {
    if payload.is_empty() || payload.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "native response is outside the frame size limit",
        ));
    }
    writer.write_all(&(payload.len() as u32).to_ne_bytes())?;
    writer.write_all(payload)
}

#[cfg(test)]
#[allow(
    clippy::items_after_test_module,
    reason = "Windows clipboard implementations are grouped after cross-platform bridge tests"
)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn test_worker() -> BridgeWorkerIdentity {
        BridgeWorkerIdentity {
            worker_id: "worker-profile-test".to_string(),
            profile_directory: "Profile Test".to_string(),
            extension_version: "0.11.0".to_string(),
            surface_version: "chatgpt-test.1".to_string(),
        }
    }

    fn test_request(kind: &str) -> HostRequest {
        HostRequest {
            kind: kind.to_string(),
            protocol_version: 1,
            request_id: None,
            task_id: None,
            nonce: None,
            submitted: None,
            task_ok: None,
            answer: None,
            model_text: None,
            conversation_url: None,
            conversation_title: None,
            progress_phase: None,
            prompt_sha256: None,
            user_turn_id: None,
            assistant_turn_id: None,
            app_binding: None,
            error_kind: None,
            task_error: None,
            clipboard_text: None,
            clipboard_token: None,
            tab_id: None,
            tab_nonce: None,
            activity_verified: None,
            activity_label: None,
            activity_duration_seconds: None,
            conversation_verified: None,
            conversation_verification_label: None,
            requested_model_profile: None,
            effective_model_profile: None,
            model_fallback: None,
            model_fallback_reason: None,
            route_retry_count: None,
            route_diagnostic_label: None,
            report_path: None,
            report_name: None,
            report_sha256: None,
            report_url: None,
            report_headers: None,
            provenance: None,
            artifact_status: None,
            artifact_warning: None,
            generated_artifacts: Vec::new(),
            surface_version: None,
            snapshot_phase: None,
            screenshot_base64: None,
            page_url: None,
            page_title: None,
            page_state: None,
            captured_at: None,
            bridge_state: None,
            active_task_ids: Vec::new(),
            worker: Some(test_worker()),
        }
    }

    fn enroll_test_worker(root: &Path) {
        enroll_extension_worker(root, &test_request("enroll-extension-worker")).unwrap();
    }
    use std::fs;
    use std::io::Cursor;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn frame(value: Value) -> Vec<u8> {
        let payload = serde_json::to_vec(&value).unwrap();
        let mut framed = Vec::new();
        write_frame(&mut framed, &payload).unwrap();
        framed
    }

    fn response(output: &[u8]) -> Value {
        let mut cursor = Cursor::new(output);
        let payload = read_frame(&mut cursor).unwrap().unwrap();
        serde_json::from_slice(&payload).unwrap()
    }

    fn test_required_app_task() -> BridgeTask {
        serde_json::from_value(json!({
            "schemaVersion": 1,
            "taskId": "task-test-app",
            "nonce": "nonce-test-app",
            "prompt": "@Example App\nInspect the fixture.",
            "model": "chatgpt-thinking-max",
            "createdAt": "2026-08-05T00:00:00Z",
            "timeoutSeconds": 60,
            "requiredApp": "Example App"
        }))
        .expect("deserialize Example App App bridge task")
    }

    #[test]
    fn required_test_app_binding_is_exact_and_turn_bound() {
        let task = test_required_app_task();
        let mut request = test_request("complete-extension-task");
        request.assistant_turn_id = Some("assistant-turn-1".to_string());
        let missing = validated_required_app_binding(&task, &request, true).unwrap_err();
        assert_eq!(missing.code, "bridge-required-app-binding-missing");

        request.app_binding = Some(json!({
            "schemaVersion": 1,
            "requiredApp": "Example App",
            "requestedApps": ["Example App"],
            "selectedApps": ["Example App"],
            "selectionVerified": true,
            "selectionEvidenceSha256": "a".repeat(64),
            "assistantTurnId": "assistant-turn-1"
        }));
        let accepted = validated_required_app_binding(&task, &request, true)
            .expect("exact Example App App binding")
            .expect("binding record");
        assert_eq!(accepted["requiredApp"], "Example App");
        assert_eq!(accepted["assistantTurnId"], "assistant-turn-1");

        request.app_binding.as_mut().unwrap()["assistantTurnId"] = json!("assistant-turn-2");
        let stale = validated_required_app_binding(&task, &request, true).unwrap_err();
        assert_eq!(stale.code, "bridge-required-app-binding-invalid");

        assert!(validated_required_app_binding(&task, &request, false)
            .expect("failed task does not claim App proof")
            .is_none());
    }

    #[test]
    fn investigate_artifact_name_accepts_zip_and_legacy_markdown() {
        assert!(valid_report_name("pro-investigation-bundle.zip"));
        assert!(valid_report_name("legacy-report.md"));
        assert!(!valid_report_name("../bundle.zip"));
        assert!(!valid_report_name("bundle.exe"));
    }

    #[test]
    fn project_route_is_validated_and_survives_native_host_serialization() {
        let route = "https://chatgpt.com/g/g-p-6a61a6e1006081918ed8a828f7691564/project";
        assert!(valid_chatgpt_project_url(route));
        assert!(!valid_chatgpt_project_url("https://chatgpt.com/"));
        assert!(!valid_chatgpt_project_url(
            "https://example.com/g/g-p-project/project"
        ));
        let task: BridgeTask = serde_json::from_value(json!({
            "schemaVersion": 1,
            "taskId": "task-project-route",
            "nonce": "project-route-nonce",
            "prompt": "read only",
            "model": "chatgpt-read-only-inspect",
            "modelProfile": "chatgpt-read-only-inspect",
            "tabNonce": "project-route-tab",
            "createdAt": "1",
            "timeoutSeconds": 90,
            "requiredWorkerId": "fa95df7c-9f6c-4044-a816-7e42ff66f36d",
            "requiredProfileDirectory": "Default",
            "projectName": "Research",
            "projectUrl": route
        }))
        .unwrap();
        assert_eq!(task.project_name.as_deref(), Some("Research"));
        assert_eq!(task.project_url.as_deref(), Some(route));
        let serialized = serde_json::to_value(task).unwrap();
        assert_eq!(serialized["projectName"], "Research");
        assert_eq!(serialized["projectUrl"], route);
    }

    #[test]
    fn generated_report_urls_are_restricted_to_task_bound_trusted_hosts() {
        assert!(valid_generated_download_url(
            "https://chatgpt.com/backend-api/conversation/abc-123/interpreter/download?message_id=m1&sandbox_path=%2Fmnt%2Fdata%2FREPRODUCTION.zip",
            "REPRODUCTION.zip"
        ));
        assert!(valid_generated_download_url(
            "https://files.oaiusercontent.com/file-abc?sig=one-time",
            "REPRODUCTION.zip"
        ));
        assert!(valid_generated_download_url(
            "https://sdmntprjapaneast.oaiusercontent.com/files/00000000-3b98-8209-9092-76199f469187/raw",
            "REPRODUCTION.zip"
        ));
        assert!(!valid_generated_download_url(
            "https://sdmntprjapaneast.oaiusercontent.com/files/00000000-3b98-8209-9092-76199f469187/not-raw",
            "REPRODUCTION.zip"
        ));
        assert!(valid_generated_download_url(
            "https://chatgpt.com/backend-api/files/download/file_abc123?conversation_id=abc-123&download_intent=true",
            "REPRODUCTION.zip"
        ));
        assert!(!valid_generated_download_url(
            "https://chatgpt.com/backend-api/conversation/abc-123/interpreter/download?message_id=m1&sandbox_path=%2Fmnt%2Fdata%2Fother.zip",
            "REPRODUCTION.zip"
        ));
        assert!(!valid_generated_download_url(
            "https://evil.example/download?sig=one-time",
            "REPRODUCTION.zip"
        ));
        assert!(trusted_loopback_proxy("http://127.0.0.1:19443"));
        assert!(trusted_loopback_proxy("https://localhost:7890"));
        assert!(!trusted_loopback_proxy("http://192.168.1.10:7890"));
        assert!(!trusted_loopback_proxy("https://evil.example:7890"));
    }

    #[test]
    fn generated_report_metadata_pointers_are_bounded_and_host_guarded() {
        let trusted = br#"{"download_url":"https://chatgpt.com/backend-api/estuary/content?id=file_abc&sig=one-time"}"#;
        assert_eq!(
            generated_report_pointer(trusted, "INTEGRATION.md").as_deref(),
            Some("https://chatgpt.com/backend-api/estuary/content?id=file_abc&sig=one-time")
        );

        let alternate =
            br#"{"url":"https://files.oaiusercontent.com/file-abc/content.md?sig=one-time"}"#;
        assert_eq!(
            generated_report_pointer(alternate, "INTEGRATION.md").as_deref(),
            Some("https://files.oaiusercontent.com/file-abc/content.md?sig=one-time")
        );

        let untrusted = br#"{"download_url":"https://evil.example/INTEGRATION.md"}"#;
        assert!(generated_report_pointer(untrusted, "INTEGRATION.md").is_none());
        assert!(
            generated_report_pointer(b"# real integration report\n", "INTEGRATION.md").is_none()
        );
        assert!(validate_generated_report_body(trusted, "INTEGRATION.md").is_err());
        let project_library = br#"{"file_id":"file_abc","file_name":"/mnt/data/SCOUT.md","mime_type":"text/markdown","is_project":true}"#;
        assert!(generated_project_library_metadata(project_library));
        assert!(validate_generated_report_body(project_library, "SCOUT.md").is_err());
        assert!(
            validate_generated_report_body(b"# real integration report\n", "INTEGRATION.md")
                .is_ok()
        );
    }

    #[test]
    fn ping_round_trip_is_framed_and_correlated() {
        let input = frame(json!({
            "type": "ping",
            "protocolVersion": 1,
            "requestId": "probe-1"
        }));
        let mut output = Vec::new();
        run(&mut Cursor::new(input), &mut output).unwrap();
        let body = response(&output);
        assert_eq!(body["ok"], true);
        assert_eq!(body["protocolVersion"], 1);
        assert_eq!(body["requestId"], "probe-1");
        assert_eq!(body["hostVersion"], HOST_VERSION);
        assert!(body.get("result").is_none());
    }

    #[test]
    fn unsupported_requests_fail_closed() {
        let input = frame(json!({
            "type": "submit-task",
            "protocolVersion": 1,
            "requestId": "probe-2"
        }));
        let mut output = Vec::new();
        run(&mut Cursor::new(input), &mut output).unwrap();
        let body = response(&output);
        assert_eq!(body["ok"], false);
        assert_eq!(body["error"]["code"], "unsupported-request");
    }

    #[test]
    fn oversized_frame_is_rejected_before_allocation() {
        let mut input = Cursor::new(((MAX_FRAME_BYTES + 1) as u32).to_ne_bytes());
        let error = read_frame(&mut input).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn partial_length_prefix_is_rejected() {
        let error = read_frame(&mut Cursor::new(vec![1_u8, 0])).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn invalid_json_receives_bounded_error_response() {
        let mut input = Vec::new();
        write_frame(&mut input, b"not-json").unwrap();
        let mut output = Vec::new();
        run(&mut Cursor::new(input), &mut output).unwrap();
        let body = response(&output);
        assert_eq!(body["ok"], false);
        assert_eq!(body["error"]["code"], "invalid-json");
    }

    #[test]
    fn extension_worker_registry_accepts_multiple_profiles_and_rejects_unenrolled_workers() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            env::temp_dir().join(format!("webai-worker-contract-{}-{unique}", process::id()));
        let request = test_request("poll-extension-task");
        let missing = poll_extension_task(&root, &request).unwrap_err();
        assert_eq!(missing.code, "bridge-worker-not-enrolled");

        enroll_test_worker(&root);
        let mut wrong = test_request("poll-extension-task");
        wrong.worker = Some(BridgeWorkerIdentity {
            worker_id: "worker-default".to_string(),
            profile_directory: "Default".to_string(),
            extension_version: "0.11.0".to_string(),
            surface_version: "chatgpt-test.1".to_string(),
        });
        let missing = poll_extension_task(&root, &wrong).unwrap_err();
        assert_eq!(missing.code, "bridge-worker-not-enrolled");

        enroll_extension_worker(&root, &wrong).unwrap();
        let result = poll_extension_task(&root, &wrong).unwrap();
        assert!(result["task"].is_null());
        let default_contract = registered_worker_contract_path(&root, "worker-default");
        assert!(default_contract.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn enrolled_worker_poll_records_versioned_heartbeat() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            env::temp_dir().join(format!("webai-native-heartbeat-{}-{unique}", process::id()));
        enroll_test_worker(&root);

        let result = poll_extension_task(&root, &test_request("poll-extension-task")).unwrap();
        assert!(result["task"].is_null());
        let heartbeat: Value =
            serde_json::from_slice(&fs::read(root.join("worker-heartbeat.json")).unwrap()).unwrap();
        assert_eq!(heartbeat["workerId"], "worker-profile-test");
        assert_eq!(heartbeat["profileDirectory"], "Profile Test");
        assert_eq!(heartbeat["extensionVersion"], "0.11.0");
        assert!(heartbeat["observedAt"].as_str().is_some());
        assert!(registered_worker_heartbeat_path(&root, "worker-profile-test").exists());

        let mut stale_heartbeat = heartbeat;
        stale_heartbeat["observedAt"] = json!("1");
        fs::write(
            root.join("worker-heartbeat.json"),
            serde_json::to_vec_pretty(&stale_heartbeat).unwrap(),
        )
        .unwrap();
        poll_extension_task(&root, &test_request("poll-extension-task-refresh")).unwrap();
        let refreshed: Value =
            serde_json::from_slice(&fs::read(root.join("worker-heartbeat.json")).unwrap()).unwrap();
        assert_ne!(refreshed["observedAt"], "1");

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn extension_task_is_atomically_claimed_and_correlated_on_completion() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = env::temp_dir().join(format!("webai-native-host-{}-{unique}", process::id()));
        let pending = root.join("pending").join("task-test.json");
        fs::create_dir_all(pending.parent().unwrap()).unwrap();
        fs::write(
            &pending,
            serde_json::to_vec(&json!({
                "schemaVersion": 1,
                "taskId": "task-test",
                "nonce": "nonce-1",
                "prompt": "Solve this.",
                "model": "chatgpt-pro",
                "modelProfile": "chatgpt-pro",
                "resultRole": "final",
                "activityRequirement": "pro-thinking",
                "attachments": [],
                "tabNonce": "tab-nonce-1",
                "keepOpen": true,
                "createdAt": "2026-07-12T00:00:00Z",
                "timeoutSeconds": 60
                ,"requiredWorkerId": "worker-profile-test"
                ,"requiredProfileDirectory": "Profile Test"
            }))
            .unwrap(),
        )
        .unwrap();

        enroll_test_worker(&root);
        let claimed = poll_extension_task(&root, &test_request("poll-extension-task")).unwrap();
        assert_eq!(claimed["task"]["taskId"], "task-test");
        assert_eq!(claimed["task"]["activityRequirement"], "pro-thinking");
        assert!(!pending.exists());
        assert!(root.join("claimed").join("task-test.json").exists());

        let prompt_sha = "a".repeat(64);
        let mut progress = test_request("record-extension-task-progress");
        progress.task_id = Some("task-test".to_string());
        progress.nonce = Some("nonce-1".to_string());
        progress.progress_phase = Some("submitted".to_string());
        progress.prompt_sha256 = Some(prompt_sha.clone());
        progress.user_turn_id = Some("conversation-turn-1".to_string());
        progress.conversation_url =
            Some("https://chatgpt.com/g/g-p-6a61a6e1006081918ed8a828f7691564/project".to_string());
        progress.captured_at = Some("2026-07-12T00:00:01Z".to_string());
        let submitted_progress = record_extension_task_progress(&root, &progress).unwrap();
        assert_eq!(submitted_progress["progress"]["phase"], "submitted");
        assert_eq!(
            submitted_progress["progress"]["userTurnId"],
            "conversation-turn-1"
        );

        let mut invalid_bound = progress;
        invalid_bound.progress_phase = Some("conversation_bound".to_string());
        invalid_bound.conversation_url = Some("https://chatgpt.com/".to_string());
        let invalid = record_extension_task_progress(&root, &invalid_bound).unwrap_err();
        assert_eq!(invalid.code, "bridge-progress-invalid");

        invalid_bound.conversation_url = Some(
            "https://chatgpt.com/g/g-p-6a61a6e1006081918ed8a828f7691564/c/abc-123".to_string(),
        );
        invalid_bound.captured_at = Some("2026-07-12T00:00:02Z".to_string());
        let bound_progress = record_extension_task_progress(&root, &invalid_bound).unwrap();
        assert_eq!(bound_progress["progress"]["phase"], "conversation_bound");
        assert_eq!(
            bound_progress["progress"]["conversationUrl"],
            "https://chatgpt.com/g/g-p-6a61a6e1006081918ed8a828f7691564/c/abc-123"
        );
        let persisted_progress: Value = serde_json::from_slice(
            &fs::read(root.join("progress").join("task-test.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(persisted_progress["phase"], "conversation_bound");

        let mut regression = invalid_bound;
        regression.progress_phase = Some("submitted".to_string());
        regression.conversation_url = Some("https://chatgpt.com/".to_string());
        let regression_result = record_extension_task_progress(&root, &regression).unwrap();
        assert_eq!(regression_result["outcome"], "already-advanced");

        let mut conflict = regression;
        conflict.user_turn_id = Some("conversation-turn-999".to_string());
        let conflict_error = record_extension_task_progress(&root, &conflict).unwrap_err();
        assert_eq!(conflict_error.code, "bridge-progress-conflict");

        // An MV3 service-worker restart loses the extension's in-memory pool,
        // not this native claim. The same enrolled worker must receive the
        // claim again, but the claim itself must never be promoted to proof
        // that the browser crossed the durable submission boundary.
        let recovered =
            poll_extension_task(&root, &test_request("poll-extension-task-recover")).unwrap();
        assert_eq!(recovered["task"]["taskId"], "task-test");
        assert_ne!(recovered["task"]["resumeSubmitted"], true);
        assert_eq!(recovered["task"]["claimRecovery"], true);
        assert_eq!(recovered["recovered"], true);

        // If the runner independently republishes an original-nonce timeout
        // recovery, native claim recovery preserves that stronger hint while
        // still marking the distinct claim-recovery condition.
        let claimed_path = root.join("claimed").join("task-test.json");
        let mut claimed_task: Value =
            serde_json::from_slice(&fs::read(&claimed_path).unwrap()).unwrap();
        claimed_task["resumeSubmitted"] = json!(true);
        fs::write(&claimed_path, serde_json::to_vec(&claimed_task).unwrap()).unwrap();
        let submitted_recovery = poll_extension_task(
            &root,
            &test_request("poll-extension-task-submitted-recover"),
        )
        .unwrap();
        assert_eq!(submitted_recovery["task"]["resumeSubmitted"], true);
        assert_eq!(submitted_recovery["task"]["claimRecovery"], true);

        let mut request = test_request("complete-extension-task");
        request.request_id = Some("request-1".to_string());
        request.task_id = Some("task-test".to_string());
        request.nonce = Some("nonce-1".to_string());
        request.submitted = Some(true);
        request.task_ok = Some(true);
        request.answer = Some("The answer is 42.".to_string());
        request.model_text = Some("Extra High".to_string());
        request.conversation_url = Some("https://chatgpt.com/c/example".to_string());
        request.conversation_title = Some("Example".to_string());
        request.assistant_turn_id = Some("conversation-turn-42".to_string());
        request.tab_id = Some(42);
        request.tab_nonce = Some("tab-nonce-1".to_string());
        request.activity_verified = Some(true);
        request.activity_label = Some("Pro thinking".to_string());
        request.activity_duration_seconds = Some(61.0);
        request.conversation_verified = Some(true);
        request.conversation_verification_label =
            Some("conversation-reloaded-with-matching-user-and-assistant-turns".to_string());
        request.requested_model_profile = Some("chatgpt-pro".to_string());
        request.effective_model_profile = Some("chatgpt-thinking-max".to_string());
        request.model_fallback = Some(true);
        request.model_fallback_reason = Some("model-route-mismatch".to_string());
        request.route_retry_count = Some(2);
        request.route_diagnostic_label =
            Some("attempt-1:self-reported-mini:GPT-5.5-mini".to_string());
        complete_extension_task(&root, &request).unwrap();
        let completed: Value = serde_json::from_slice(
            &fs::read(root.join("completed").join("task-test.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(completed["ok"], true);
        assert_eq!(completed["answer"], "The answer is 42.");
        assert_eq!(completed["nonce"], "nonce-1");
        assert_eq!(completed["tabId"], 42);
        assert_eq!(completed["activityDurationSeconds"], 61.0);
        assert_eq!(completed["conversationVerified"], true);
        assert_eq!(completed["assistantTurnId"], "conversation-turn-42");
        assert_eq!(completed["requestedModelProfile"], "chatgpt-pro");
        assert_eq!(completed["effectiveModelProfile"], "chatgpt-thinking-max");
        assert_eq!(completed["modelFallback"], true);
        assert_eq!(completed["modelFallbackReason"], "model-route-mismatch");
        assert_eq!(completed["routeRetryCount"], 2);
        assert_eq!(
            completed["routeDiagnosticLabel"],
            "attempt-1:self-reported-mini:GPT-5.5-mini"
        );
        // Cleanup is deliberately non-destructive, so the old claimed file can
        // remain.  Its terminal receipt must nevertheless prevent any future
        // recovery delivery.
        let terminal =
            poll_extension_task(&root, &test_request("poll-extension-task-terminal")).unwrap();
        assert!(terminal["task"].is_null());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn investigate_report_is_staged_and_hashed_locally() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = env::temp_dir().join(format!("webai-native-report-{}-{unique}", process::id()));
        let pending = root.join("pending").join("task-report.json");
        let download_dir = root.join("download-staging").join("task-report");
        fs::create_dir_all(&download_dir).unwrap();
        fs::create_dir_all(pending.parent().unwrap()).unwrap();
        fs::write(
            &pending,
            serde_json::to_vec(&json!({
                "schemaVersion": 1,
                "taskId": "task-report",
                "nonce": "nonce-report",
                "prompt": "WEBAI-REQUIRED-REPORT: report.md",
                "model": "chatgpt-pro",
                "modelProfile": "chatgpt-pro",
                "resultRole": "final",
                "activityRequirement": "pro-thinking",
                "intent": "investigate",
                "requiredReportName": "report.md",
                "reportDownloadDir": download_dir,
                "attachments": [],
                "tabNonce": "tab-report",
                "keepOpen": true,
                "createdAt": "2026-07-19T00:00:00Z",
                "timeoutSeconds": 60,
                "requiredWorkerId": "worker-profile-test",
                "requiredProfileDirectory": "Profile Test"
            }))
            .unwrap(),
        )
        .unwrap();
        enroll_test_worker(&root);
        poll_extension_task(&root, &test_request("poll-extension-task")).unwrap();

        let mut text_only = test_request("complete-extension-task");
        text_only.task_id = Some("task-report".to_string());
        text_only.nonce = Some("nonce-report".to_string());
        text_only.submitted = Some(true);
        text_only.task_ok = Some(true);
        text_only.answer =
            Some("A complete investigation answer without a downloadable report.".to_string());
        text_only.provenance = Some("pro_verified".to_string());
        text_only.artifact_status = Some("unavailable".to_string());
        complete_extension_task(&root, &text_only).unwrap();
        let text_only_completed: Value = serde_json::from_slice(
            &fs::read(root.join("completed").join("task-report.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(text_only_completed["researchResult"], "complete");
        assert_eq!(text_only_completed["provenance"], "pro_verified");
        assert_eq!(text_only_completed["artifactStatus"], "unavailable");

        let downloaded = root
            .join("download-staging")
            .join("task-report")
            .join("browser-download-guid");
        let body = b"# Verified report\n";
        fs::write(&downloaded, body).unwrap();
        let digest = sha256_hex(body);
        let mut stage = test_request("stage-task-report");
        stage.task_id = Some("task-report".to_string());
        stage.nonce = Some("nonce-report".to_string());
        stage.report_path = Some(downloaded.to_string_lossy().to_string());
        stage.report_name = Some("report.md".to_string());
        stage.report_sha256 = Some(digest.clone());
        let staged = stage_task_report(&root, &stage).unwrap();
        assert_eq!(staged["reportSha256"], digest);
        assert!(!downloaded.exists());

        let outside = root.join("outside-report.md");
        fs::write(&outside, body).unwrap();
        let mut outside_stage = test_request("stage-task-report");
        outside_stage.task_id = Some("task-report".to_string());
        outside_stage.nonce = Some("nonce-report".to_string());
        outside_stage.report_path = Some(outside.to_string_lossy().to_string());
        outside_stage.report_name = Some("report.md".to_string());
        let error = stage_task_report(&root, &outside_stage).unwrap_err();
        assert_eq!(error.code, "bridge-report-outside-task-staging");

        let mut complete = test_request("complete-extension-task");
        complete.task_id = Some("task-report".to_string());
        complete.nonce = Some("nonce-report".to_string());
        complete.submitted = Some(true);
        complete.task_ok = Some(true);
        complete.answer = Some("A complete investigation answer with a report link.".to_string());
        complete_extension_task(&root, &complete).unwrap();
        let completed: Value = serde_json::from_slice(
            &fs::read(root.join("completed").join("task-report.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(completed["reportName"], "report.md");
        assert_eq!(completed["reportSha256"], sha256_hex(body));
        assert_eq!(completed["researchResult"], "complete");
        assert_eq!(completed["artifactStatus"], "downloaded");
        assert_eq!(
            fs::read(root.join("reports").join("task-report").join("report.md")).unwrap(),
            body
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ordinary_ask_artifact_download_passes_claimed_task_correlation() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = env::temp_dir().join(format!(
            "webai-native-ask-artifact-{}-{unique}",
            process::id()
        ));
        let pending = root.join("pending").join("task-ask-artifact.json");
        let download_dir = root.join("download-staging").join("task-ask-artifact");
        fs::create_dir_all(&download_dir).unwrap();
        fs::create_dir_all(pending.parent().unwrap()).unwrap();
        fs::write(
            &pending,
            serde_json::to_vec(&json!({
                "schemaVersion": 1,
                "taskId": "task-ask-artifact",
                "nonce": "nonce-ask-artifact",
                "prompt": "Create answer.md",
                "model": "chatgpt-thinking-max",
                "modelProfile": "chatgpt-thinking-max",
                "resultRole": "final",
                "activityRequirement": "not-required",
                "intent": "ask",
                "reportDownloadDir": download_dir,
                "attachments": [],
                "tabNonce": "tab-ask-artifact",
                "keepOpen": true,
                "createdAt": "2026-08-01T00:00:00Z",
                "timeoutSeconds": 60,
                "requiredWorkerId": "worker-profile-test",
                "requiredProfileDirectory": "Profile Test"
            }))
            .unwrap(),
        )
        .unwrap();
        enroll_test_worker(&root);
        poll_extension_task(&root, &test_request("poll-extension-task")).unwrap();

        let mut download = test_request("download-task-report");
        download.task_id = Some("task-ask-artifact".to_string());
        download.nonce = Some("nonce-ask-artifact".to_string());
        download.report_name = Some("answer.md".to_string());
        let error = download_task_report(&root, &download).unwrap_err();
        assert_eq!(error.code, "bridge-invalid-report-url");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn correlated_task_snapshot_is_saved_with_page_evidence() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            env::temp_dir().join(format!("webai-native-snapshot-{}-{unique}", process::id()));
        let claimed = root.join("claimed").join("task-snapshot.json");
        fs::create_dir_all(claimed.parent().unwrap()).unwrap();
        fs::write(
            &claimed,
            serde_json::to_vec(&json!({
                "schemaVersion": 1,
                "taskId": "task-snapshot",
                "nonce": "nonce-snapshot",
                "prompt": "Inspect this task.",
                "model": "chatgpt-thinking-max",
                "modelProfile": "chatgpt-thinking-max",
                "resultRole": "connector-intermediate",
                "activityRequirement": "not-required",
                "attachments": [],
                "tabNonce": "tab-snapshot",
                "keepOpen": true,
                "createdAt": "2026-07-14T00:00:00Z",
                "timeoutSeconds": 60
                ,"requiredWorkerId": "worker-profile-test"
                ,"requiredProfileDirectory": "Profile Test"
            }))
            .unwrap(),
        )
        .unwrap();
        let jpeg = [0xff_u8, 0xd8, 0xff, 0xd9];
        enroll_test_worker(&root);
        write_json_atomic(
            &root.join("claims").join("task-snapshot.json"),
            &json!({
                "schemaVersion": 1,
                "taskId": "task-snapshot",
                "nonce": "nonce-snapshot",
                "workerId": "worker-profile-test",
                "profileDirectory": "Profile Test",
                "extensionVersion": "0.11.0",
                "claimedAt": "2026-07-14T23:29:59Z"
            }),
        )
        .unwrap();
        let mut request = test_request("save-task-snapshot");
        request.request_id = Some("snapshot-1".to_string());
        request.task_id = Some("task-snapshot".to_string());
        request.nonce = Some("nonce-snapshot".to_string());
        request.tab_id = Some(7);
        request.tab_nonce = Some("tab-snapshot".to_string());
        request.snapshot_phase = Some("post-submit".to_string());
        request.screenshot_base64 = Some(BASE64_STANDARD.encode(jpeg));
        request.page_url = Some("https://chatgpt.com/c/example".to_string());
        request.page_title = Some("Thinking task".to_string());
        request.page_state = Some(json!({"userCount": 1, "generating": true}));
        request.captured_at = Some("2026-07-14T23:30:00.000Z".to_string());
        let result = save_task_snapshot(&root, &request).unwrap();
        let image_path = PathBuf::from(result["imagePath"].as_str().unwrap());
        let metadata_path = PathBuf::from(result["metadataPath"].as_str().unwrap());
        assert_eq!(fs::read(image_path).unwrap(), jpeg);
        let metadata: Value = serde_json::from_slice(&fs::read(metadata_path).unwrap()).unwrap();
        assert_eq!(metadata["taskId"], "task-snapshot");
        assert_eq!(metadata["nonce"], "nonce-snapshot");
        assert_eq!(metadata["phase"], "post-submit");
        assert_eq!(metadata["pageState"]["generating"], true);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn extension_workers_claim_distinct_pending_tasks() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = env::temp_dir().join(format!(
            "webai-native-host-concurrent-{}-{unique}",
            process::id()
        ));
        let pending = root.join("pending");
        fs::create_dir_all(&pending).unwrap();
        for task_id in ["task-one", "task-two", "task-three"] {
            fs::write(
                pending.join(format!("{task_id}.json")),
                serde_json::to_vec(&json!({
                    "schemaVersion": 1,
                    "taskId": task_id,
                    "nonce": format!("nonce-{task_id}"),
                    "prompt": format!("Prompt for {task_id}"),
                    "model": "chatgpt-pro",
                    "modelProfile": "chatgpt-pro",
                    "resultRole": "final",
                    "activityRequirement": "pro-thinking",
                    "attachments": [],
                    "tabNonce": format!("tab-{task_id}"),
                    "keepOpen": true,
                    "createdAt": "2026-07-13T00:00:00Z",
                    "timeoutSeconds": 60
                    ,"requiredWorkerId": "worker-profile-test"
                    ,"requiredProfileDirectory": "Profile Test"
                }))
                .unwrap(),
            )
            .unwrap();
        }

        enroll_test_worker(&root);
        let mut claimed = Vec::new();
        let mut request = test_request("poll-extension-task");
        for _ in 0..3 {
            request.active_task_ids = claimed.clone();
            let response = poll_extension_task(&root, &request).unwrap();
            let task_id = response["task"]["taskId"].as_str().unwrap().to_string();
            assert_ne!(response["task"]["resumeSubmitted"], true);
            claimed.push(task_id);
        }
        claimed.sort();
        assert_eq!(claimed, ["task-one", "task-three", "task-two"]);
        assert_eq!(fs::read_dir(&pending).unwrap().count(), 0);
        assert_eq!(fs::read_dir(root.join("claimed")).unwrap().count(), 3);

        // Losing the extension's in-memory active set simulates MV3 suspension.
        // An empty list must recover one live claim without falsely asserting
        // that the browser already submitted it.
        let recovered = poll_extension_task(&root, &test_request("poll-extension-task")).unwrap();
        assert!(claimed.contains(&recovered["task"]["taskId"].as_str().unwrap().to_string()));
        assert_ne!(recovered["task"]["resumeSubmitted"], true);
        assert_eq!(recovered["task"]["claimRecovery"], true);
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(windows)]
enum ClipboardSnapshot {
    Image {
        width: usize,
        height: usize,
        bytes: Vec<u8>,
    },
    Text(String),
    Empty,
}

#[cfg(windows)]
static CLIPBOARD_SNAPSHOTS: OnceLock<Mutex<HashMap<String, ClipboardSnapshot>>> = OnceLock::new();

#[cfg(windows)]
fn clipboard_snapshots() -> &'static Mutex<HashMap<String, ClipboardSnapshot>> {
    CLIPBOARD_SNAPSHOTS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(windows)]
fn clipboard_swap(request: &HostRequest) -> Result<Value, HostError> {
    let token = request
        .request_id
        .clone()
        .filter(|value| valid_nonce(value))
        .ok_or_else(|| bridge_error("clipboard-invalid-request", "requestId is required"))?;
    let text = request
        .clipboard_text
        .as_deref()
        .filter(|value| !value.is_empty() && value.len() <= 4096)
        .ok_or_else(|| bridge_error("clipboard-invalid-request", "clipboardText is required"))?;
    let mut clipboard = arboard::Clipboard::new()
        .map_err(|error| bridge_error("clipboard-unavailable", error.to_string()))?;
    let snapshot = match clipboard.get_image() {
        Ok(image) => ClipboardSnapshot::Image {
            width: image.width,
            height: image.height,
            bytes: image.bytes.into_owned(),
        },
        Err(_) => match clipboard.get_text() {
            Ok(previous) => ClipboardSnapshot::Text(previous),
            Err(_) => ClipboardSnapshot::Empty,
        },
    };
    clipboard
        .set_text(text.to_string())
        .map_err(|error| bridge_error("clipboard-write-failed", error.to_string()))?;
    clipboard_snapshots()
        .lock()
        .map_err(|_| {
            bridge_error(
                "clipboard-state-failed",
                "clipboard snapshot lock is poisoned",
            )
        })?
        .insert(token.clone(), snapshot);
    Ok(json!({ "token": token }))
}

#[cfg(not(windows))]
fn clipboard_swap(request: &HostRequest) -> Result<Value, HostError> {
    let _ = &request.clipboard_text;
    Err(bridge_error(
        "clipboard-unsupported",
        "native clipboard swap is only available on Windows",
    ))
}

#[cfg(windows)]
fn clipboard_restore(request: &HostRequest) -> Result<Value, HostError> {
    let token = request
        .clipboard_token
        .as_deref()
        .filter(|value| valid_nonce(value))
        .ok_or_else(|| bridge_error("clipboard-invalid-request", "clipboardToken is required"))?;
    let snapshot = clipboard_snapshots()
        .lock()
        .map_err(|_| {
            bridge_error(
                "clipboard-state-failed",
                "clipboard snapshot lock is poisoned",
            )
        })?
        .remove(token)
        .ok_or_else(|| {
            bridge_error(
                "clipboard-snapshot-missing",
                "clipboard snapshot was not found",
            )
        })?;
    let mut clipboard = arboard::Clipboard::new()
        .map_err(|error| bridge_error("clipboard-unavailable", error.to_string()))?;
    match snapshot {
        ClipboardSnapshot::Image {
            width,
            height,
            bytes,
        } => clipboard.set_image(arboard::ImageData {
            width,
            height,
            bytes: Cow::Owned(bytes),
        }),
        ClipboardSnapshot::Text(text) => clipboard.set_text(text),
        ClipboardSnapshot::Empty => clipboard.clear(),
    }
    .map_err(|error| bridge_error("clipboard-restore-failed", error.to_string()))?;
    Ok(json!({ "restored": true }))
}

#[cfg(not(windows))]
fn clipboard_restore(request: &HostRequest) -> Result<Value, HostError> {
    let _ = &request.clipboard_token;
    Err(bridge_error(
        "clipboard-unsupported",
        "native clipboard restore is only available on Windows",
    ))
}

#[cfg(windows)]
fn clipboard_paste() -> Result<Value, HostError> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VK_CONTROL, VK_V,
    };

    fn keyboard_input(virtual_key: u16, flags: u32) -> INPUT {
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: virtual_key,
                    wScan: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    let inputs = [
        keyboard_input(VK_CONTROL, 0),
        keyboard_input(VK_V, 0),
        keyboard_input(VK_V, KEYEVENTF_KEYUP),
        keyboard_input(VK_CONTROL, KEYEVENTF_KEYUP),
    ];
    let sent = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        )
    };
    if sent != inputs.len() as u32 {
        return Err(bridge_error(
            "clipboard-paste-failed",
            format!(
                "Windows SendInput accepted {sent} of {} keyboard events: {}",
                inputs.len(),
                io::Error::last_os_error()
            ),
        ));
    }
    std::thread::sleep(Duration::from_millis(75));
    Ok(json!({ "sent": sent }))
}

#[cfg(not(windows))]
fn clipboard_paste() -> Result<Value, HostError> {
    Err(bridge_error(
        "clipboard-unsupported",
        "native clipboard paste is only available on Windows",
    ))
}
