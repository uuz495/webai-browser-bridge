use gate::auth::wire::{
    HEADER_CONNECTOR_INTERMEDIATE_CAPABILITY, HEADER_TASK_CAPABILITY, HEADER_WORKFLOW_LEASE,
};
use reqwest::blocking::Client;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use reqwest::StatusCode;
use serde_json::{json, Value};
use std::env;
use std::error::Error;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:8765";
pub const POLL_INTERVAL: Duration = Duration::from_secs(2);

const TERMINAL_OK: &[&str] = &["done", "confirmed", "reaped"];
const TERMINAL_ERR: &[&str] = &["error", "cancelled"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperError {
    pub message: String,
    pub kind: String,
}

impl HelperError {
    pub fn new(message: impl Into<String>, kind: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: kind.into(),
        }
    }
}

impl fmt::Display for HelperError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for HelperError {}

fn non_empty_json_string<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// A Confirmed/Reaped lifecycle state preserves the original provider outcome in `outcome` and,
/// for compatibility with older Core versions, in `error_kind`. Never classify lifecycle cleanup
/// itself as success.
pub fn terminal_result_error(value: &Value) -> Option<HelperError> {
    let status = non_empty_json_string(value, "status").unwrap_or("");
    let outcome = non_empty_json_string(value, "outcome");
    let error_kind = non_empty_json_string(value, "error_kind");
    let failed = matches!(status, "error" | "cancelled")
        || matches!(outcome, Some("error" | "cancelled"))
        || error_kind.is_some();
    if !failed {
        return None;
    }
    let kind = error_kind
        .or(outcome)
        .filter(|value| *value != "success")
        .unwrap_or("error");
    let message = non_empty_json_string(value, "error_message")
        .unwrap_or("task ended without a successful provider result");
    Some(HelperError::new(message, kind))
}

fn validate_terminal_result(value: &Value) -> Result<(), HelperError> {
    let status = non_empty_json_string(value, "status").unwrap_or("");
    if terminal_result_error(value).is_some() {
        return Ok(());
    }
    if !TERMINAL_OK.contains(&status) {
        return Ok(());
    }
    let result_text = non_empty_json_string(value, "result_text");
    if let Some(raw_outcome) = value.get("outcome") {
        if raw_outcome.is_null() {
            // Compatibility with pre-outcome Core releases: `done` plus a non-empty answer and no
            // error fields was the complete success contract. Cleanup lifecycle states such as
            // confirmed/reaped are never inferred as success without an explicit provider outcome.
            if status != "done" {
                return Err(HelperError::new(
                    format!("terminal task state {status} has no valid provider outcome"),
                    "terminal-result-invalid",
                ));
            }
        } else if non_empty_json_string(value, "outcome") != Some("success") {
            return Err(HelperError::new(
                format!("terminal task state {status} has no valid provider outcome"),
                "terminal-result-invalid",
            ));
        }
    }
    if result_text.is_none() {
        return Err(HelperError::new(
            format!("terminal task state {status} has no answer text"),
            "empty-answer",
        ));
    }
    Ok(())
}

impl From<std::io::Error> for HelperError {
    fn from(err: std::io::Error) -> Self {
        Self::new(err.to_string(), "helper-error")
    }
}

impl From<serde_json::Error> for HelperError {
    fn from(err: serde_json::Error) -> Self {
        Self::new(err.to_string(), "helper-error")
    }
}

pub fn resolve_base_url(cli: Option<&str>) -> String {
    if let Some(value) = cli {
        if !value.is_empty() {
            return trim_base_url(value);
        }
    }
    if let Ok(value) = env::var("WEBAI_DISPATCH_URL") {
        if !value.is_empty() {
            return trim_base_url(&value);
        }
    }
    let config = default_config_path();
    if let Some(port) = config_port(&config) {
        return format!("http://127.0.0.1:{port}");
    }
    DEFAULT_BASE_URL.to_string()
}

pub fn resolve_base_url_with_config(
    cli: Option<&str>,
    env_value: Option<&str>,
    config_path: &Path,
) -> String {
    if let Some(value) = cli {
        if !value.is_empty() {
            return trim_base_url(value);
        }
    }
    if let Some(value) = env_value {
        if !value.is_empty() {
            return trim_base_url(value);
        }
    }
    if let Some(port) = config_port(config_path) {
        return format!("http://127.0.0.1:{port}");
    }
    DEFAULT_BASE_URL.to_string()
}

pub fn config_port(config_path: &Path) -> Option<u64> {
    let text = fs::read_to_string(config_path).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let mut in_server = false;
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            in_server = line == "[server]";
            continue;
        }
        if in_server && line.starts_with("port") {
            if let Some((_, rhs)) = line.split_once('=') {
                let digits: String = rhs
                    .trim_start()
                    .chars()
                    .take_while(|ch| ch.is_ascii_digit())
                    .collect();
                if !digits.is_empty() {
                    if let Ok(port) = digits.parse::<u64>() {
                        return Some(port);
                    }
                }
            }
        }
    }
    None
}

pub fn health_check(base_url: &str, token: Option<&str>) -> Result<(), HelperError> {
    let authorization = bearer_header(token);
    let mut headers: Vec<(&str, &str)> = Vec::new();
    if let Some(value) = authorization.as_deref() {
        headers.push((AUTHORIZATION.as_str(), value));
    }
    http_json("GET", &format!("{base_url}/healthz"), None, headers, 5.0)
        .map(|_| ())
        .map_err(|err| {
            let detail = match err.kind.as_str() {
                "daemon-timeout" => "the local daemon health check timed out",
                "daemon-http-error" => "the local daemon rejected the health check",
                _ => "the local daemon could not be reached",
            };
            HelperError::new(
                format!(
                    "webai-dispatch daemon is not ready: {detail}; start or restart it and retry"
                ),
                "daemon-unreachable",
            )
        })
}

#[allow(clippy::too_many_arguments)]
pub fn submit(
    base_url: &str,
    token: Option<&str>,
    lease: Option<&str>,
    prompt: &str,
    attachments: &[String],
    intent: Option<&str>,
    temporary: bool,
    // S6 enforce boundary: when a workflow-aware orchestrator pre-mints a BOUND lease, it also
    // passes the bound task id, which the daemon requires to equal the lease's task_id. `None` on
    // the cooperative path (the daemon generates the id).
    workflow_task_id: Option<&str>,
) -> Result<Value, HelperError> {
    submit_with_options(
        base_url,
        token,
        prompt,
        attachments,
        SubmitOptions {
            lease,
            intent,
            temporary,
            workflow_task_id,
            ..SubmitOptions::default()
        },
    )
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SubmitOptions<'a> {
    pub lease: Option<&'a str>,
    pub intent: Option<&'a str>,
    pub temporary: bool,
    pub workflow_task_id: Option<&'a str>,
    pub auto_workflow: Option<bool>,
    pub parent_task_id: Option<&'a str>,
    pub parent_capability: Option<&'a str>,
    pub model: Option<&'a str>,
    pub chatgpt_project: Option<&'a str>,
    /// Exact Developer Mode App required for this ChatGPT task.
    pub required_app: Option<&'a str>,
    pub connector_intermediate_capability: Option<&'a str>,
}

pub fn submit_with_options(
    base_url: &str,
    token: Option<&str>,
    prompt: &str,
    attachments: &[String],
    options: SubmitOptions<'_>,
) -> Result<Value, HelperError> {
    let intent = options.intent.unwrap_or("implement");
    let mut body = json!({
        "provider": "chatgpt",
        "prompt": prompt,
        "attachments": attachments,
        "one_shot": options.temporary,
        "expects_followup": !options.temporary,
        "intent": intent,
    });
    if let Some(id) = options.workflow_task_id.filter(|v| !v.is_empty()) {
        body["workflow_task_id"] = json!(id);
    }
    if let Some(auto) = options.auto_workflow {
        body["auto_workflow"] = json!(auto);
    }
    if let Some(parent) = options.parent_task_id.filter(|value| !value.is_empty()) {
        body["parent_task_id"] = json!(parent);
    }
    if let Some(model) = options.model.filter(|value| !value.is_empty()) {
        body["model"] = json!(model);
    }
    if let Some(app) = options
        .required_app
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        body["required_app"] = json!(app);
    }
    let chatgpt_project_header = options
        .chatgpt_project
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| {
            use base64::Engine as _;
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value.as_bytes())
        });
    let authorization = bearer_header(token);
    let mut headers: Vec<(&str, &str)> = Vec::new();
    if let Some(value) = authorization.as_deref() {
        headers.push((AUTHORIZATION.as_str(), value));
    }
    if let Some(value) = options.lease.filter(|value| !value.is_empty()) {
        headers.push((HEADER_WORKFLOW_LEASE, value));
    }
    if let Some(value) = options.parent_capability.filter(|value| !value.is_empty()) {
        headers.push((HEADER_TASK_CAPABILITY, value));
    }
    if let Some(value) = chatgpt_project_header.as_deref() {
        headers.push(("x-webai-chatgpt-project-b64", value));
    }
    if let Some(value) = options
        .connector_intermediate_capability
        .filter(|value| !value.is_empty())
    {
        headers.push((HEADER_CONNECTOR_INTERMEDIATE_CAPABILITY, value));
    }
    http_json(
        "POST",
        &format!("{base_url}/v1/tasks"),
        Some(&body),
        headers,
        30.0,
    )
}

pub fn confirm_done(
    base_url: &str,
    token: Option<&str>,
    capability: Option<&str>,
    task_id: &str,
) -> Result<Value, HelperError> {
    let authorization = bearer_header(token);
    let mut headers: Vec<(&str, &str)> = Vec::new();
    if let Some(value) = authorization.as_deref() {
        headers.push((AUTHORIZATION.as_str(), value));
    }
    if let Some(value) = capability.filter(|value| !value.is_empty()) {
        headers.push((HEADER_TASK_CAPABILITY, value));
    }
    http_json(
        "POST",
        &format!("{base_url}/v1/tasks/{task_id}/confirm-done"),
        Some(&json!({})),
        headers,
        30.0,
    )
}

/// One terminal-or-not GET of a task's result row. Split out of `poll_result` so the polling
/// loop can be driven with an injected fetcher in tests (no real HTTP / no real clock).
fn fetch_result_once(
    base_url: &str,
    token: Option<&str>,
    capability: Option<&str>,
    task_id: &str,
) -> Result<Value, HelperError> {
    let authorization = bearer_header(token);
    let mut headers: Vec<(&str, &str)> = Vec::new();
    if let Some(value) = authorization.as_deref() {
        headers.push((AUTHORIZATION.as_str(), value));
    }
    if let Some(value) = capability.filter(|value| !value.is_empty()) {
        headers.push((HEADER_TASK_CAPABILITY, value));
    }
    http_json(
        "GET",
        &format!("{base_url}/v1/tasks/{task_id}/result"),
        None,
        headers,
        30.0,
    )
}

/// Outcome of the injectable polling core. `Terminal` carries the terminal result row; `TimedOut`
/// carries the last observed status so the caller can decide on cancellation + error wording.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PollOutcome {
    Terminal(Value),
    TimedOut { last_status: String },
}

/// Injectable polling core (Phase 1): `now`/`sleep` make the clock and the wait deterministic in
/// tests (mirroring `daemon::wait_until_ready`), `fetch` returns one result row, and `on_poll` is a
/// heartbeat hook called once per non-terminal poll that has NOT hit the deadline (the timing-out
/// poll emits none — its status rides the wait-timeout error), with `(status, elapsed)`. Returns
/// `TimedOut` (rather than erroring) once the deadline passes so the public wrapper owns cancel + error.
fn poll_result_inner(
    deadline: Instant,
    poll_interval: Duration,
    start: Instant,
    now: impl Fn() -> Instant,
    mut sleep: impl FnMut(Duration),
    mut fetch: impl FnMut() -> Result<Value, HelperError>,
    mut on_poll: impl FnMut(&str, Duration),
) -> Result<PollOutcome, HelperError> {
    let mut unsettled_terminal_polls = 0_u8;
    loop {
        let res = fetch()?;
        let status = res
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if TERMINAL_OK.contains(&status.as_str()) || TERMINAL_ERR.contains(&status.as_str()) {
            match validate_terminal_result(&res) {
                Ok(()) => return Ok(PollOutcome::Terminal(res)),
                Err(error)
                    if TERMINAL_OK.contains(&status.as_str())
                        && matches!(
                            error.kind.as_str(),
                            "terminal-result-invalid" | "empty-answer"
                        )
                        && unsettled_terminal_polls < 5
                        && now() < deadline =>
                {
                    unsettled_terminal_polls += 1;
                    let current = now();
                    on_poll("finalizing", current.saturating_duration_since(start));
                    sleep(poll_interval);
                    continue;
                }
                Err(error) => return Err(error),
            }
        }
        // Check the deadline AFTER fetching so a task that goes terminal exactly at the deadline is
        // still finalized (near-miss) rather than reported as a timeout. Capture the clock ONCE so the
        // deadline check and the heartbeat elapsed share a single instant (cleaner for injected clocks).
        let current = now();
        if current >= deadline {
            return Ok(PollOutcome::TimedOut {
                last_status: status,
            });
        }
        // Heartbeat on each non-terminal poll that has NOT hit the deadline; the timing-out poll emits
        // none (its last status rides the wait-timeout error instead).
        on_poll(&status, current.saturating_duration_since(start));
        sleep(poll_interval);
    }
}

pub fn poll_result(
    base_url: &str,
    token: Option<&str>,
    capability: Option<&str>,
    task_id: &str,
    deadline: Instant,
) -> Result<Value, HelperError> {
    let start = Instant::now();
    let outcome = poll_result_inner(
        deadline,
        POLL_INTERVAL,
        start,
        Instant::now,
        thread::sleep,
        || fetch_result_once(base_url, token, capability, task_id),
        |status, elapsed| {
            // Heartbeat: fixed-cardinality progress to stderr so a long wait isn't blind. Carries
            // only the caller's own task id + status + elapsed seconds — never result content.
            eprintln!(
                "[webai] waiting task={task_id} status={status} elapsed={}s",
                elapsed.as_secs()
            );
        },
    )?;
    match outcome {
        PollOutcome::Terminal(res) => Ok(res),
        PollOutcome::TimedOut { last_status } => {
            // Timeout is terminal intent: best-effort POST cancel so the daemon task does not orphan
            // (run on, hold the web slot) after the executor stops waiting. The cancel result is
            // intentionally ignored — a failed cancel must not mask the timeout the caller asked about.
            let cancelled = cancel(base_url, token, capability, task_id).is_ok();
            Err(HelperError::new(
                format!(
                    "Timed out waiting for task {task_id} (last status={last_status}); \
                     cancel {}.",
                    if cancelled { "sent" } else { "attempt failed" }
                ),
                "wait-timeout",
            ))
        }
    }
}

pub fn cancel(
    base_url: &str,
    token: Option<&str>,
    capability: Option<&str>,
    task_id: &str,
) -> Result<Value, HelperError> {
    let authorization = bearer_header(token);
    let mut headers: Vec<(&str, &str)> = Vec::new();
    if let Some(value) = authorization.as_deref() {
        headers.push((AUTHORIZATION.as_str(), value));
    }
    if let Some(value) = capability.filter(|value| !value.is_empty()) {
        headers.push((HEADER_TASK_CAPABILITY, value));
    }
    http_json(
        "POST",
        &format!("{base_url}/v1/tasks/{task_id}/cancel"),
        None,
        headers,
        30.0,
    )
}

fn http_json(
    method: &str,
    url: &str,
    body: Option<&Value>,
    headers: Vec<(&str, &str)>,
    timeout_s: f64,
) -> Result<Value, HelperError> {
    let timeout = Duration::from_secs_f64(timeout_s);
    let client = Client::builder()
        .timeout(timeout)
        .build()
        .map_err(transport_error)?;
    let mut req = match method {
        "GET" => client.get(url),
        "POST" => client.post(url),
        _ => {
            return Err(HelperError::new(
                format!("unsupported method: {method}"),
                "helper-error",
            ))
        }
    };
    for (name, value) in headers {
        if !value.is_empty() {
            req = req.header(name, value);
        }
    }
    if let Some(body) = body {
        req = req.header(CONTENT_TYPE, "application/json").json(body);
    }
    let resp = req.send().map_err(transport_error)?;
    let status = resp.status();
    let text = resp.text().map_err(transport_error)?;
    if !status.is_success() {
        return Err(daemon_http_error(status, &text));
    }
    if text.trim().is_empty() {
        Ok(json!({}))
    } else {
        serde_json::from_str(&text).map_err(HelperError::from)
    }
}

fn bearer_header(token: Option<&str>) -> Option<String> {
    token
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(|token| format!("Bearer {token}"))
}

fn transport_error(err: reqwest::Error) -> HelperError {
    if err.is_timeout() {
        return HelperError::new("daemon request timed out", "daemon-timeout");
    }
    if err.is_connect() {
        return HelperError::new("daemon connection failed", "daemon-unreachable");
    }
    if let Some(status) = err.status() {
        return HelperError::new(
            format!("daemon returned HTTP {}", status.as_u16()),
            "daemon-http-error",
        );
    }
    HelperError::new("daemon request failed", "daemon-transport-error")
}

fn daemon_http_error(status: StatusCode, text: &str) -> HelperError {
    let mut kind = format!("daemon-http-{}", status.as_u16());
    let mut message = format!("daemon returned HTTP {}", status.as_u16());
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        if let Some(error_kind) = value
            .get("error_kind")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            kind = error_kind.to_string();
        }
        if let Some(error_message) = value
            .get("error_message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            message = error_message.to_string();
        }
    }
    if status == StatusCode::FORBIDDEN
        && (kind.contains("lease") || message.to_ascii_lowercase().contains("lease"))
    {
        message.push_str(
            "; verify that the executor can read the daemon lease signing key and that the daemon and executor use the same key",
        );
    }
    HelperError::new(message, kind)
}

pub fn readyz(base_url: &str) -> crate::daemon::ReadyProbe {
    match http_json("GET", &format!("{base_url}/readyz"), None, Vec::new(), 5.0) {
        Ok(value) => {
            if value.get("ready").and_then(Value::as_bool) == Some(true) {
                crate::daemon::ReadyProbe::Ready
            } else {
                crate::daemon::ReadyProbe::NotReady
            }
        }
        Err(err) if err.kind == "daemon-unreachable" => {
            crate::daemon::ReadyProbe::ConnectionRefused
        }
        Err(_) => crate::daemon::ReadyProbe::NotReady,
    }
}

pub fn is_connection_refused(err: &HelperError) -> bool {
    err.kind == "daemon-unreachable"
}

fn default_config_path() -> PathBuf {
    for key in ["HOME", "USERPROFILE"] {
        if let Ok(home) = env::var(key) {
            if !home.is_empty() {
                return PathBuf::from(home).join(".webai-dispatch/config.toml");
            }
        }
    }
    if let (Ok(drive), Ok(path)) = (env::var("HOMEDRIVE"), env::var("HOMEPATH")) {
        if !drive.is_empty() && !path.is_empty() {
            return PathBuf::from(format!("{drive}{path}")).join(".webai-dispatch/config.toml");
        }
    }
    PathBuf::from("~/.webai-dispatch/config.toml")
}

fn trim_base_url(value: &str) -> String {
    value.trim_end_matches('/').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn submit_posts_intent_in_request_body() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("local test addr");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            let request = read_http_request(&mut stream);
            let response_body = r#"{"task_id":"task-1"}"#;
            write!(
                stream,
                "HTTP/1.1 201 Created\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                response_body.len(),
                response_body
            )
            .expect("write response");
            request
        });

        let attachments = vec!["brief.md".to_string()];
        let response = submit(
            &format!("http://{addr}"),
            None,
            None,
            "review this change",
            &attachments,
            Some("review"),
            true,
            None,
        )
        .expect("submit succeeds");
        assert_eq!(response["task_id"].as_str(), Some("task-1"));

        let request = server.join().expect("server thread");
        let body = request.split("\r\n\r\n").nth(1).expect("request has body");
        let json: serde_json::Value = serde_json::from_str(body).expect("request body is json");
        assert_eq!(json["provider"].as_str(), Some("chatgpt"));
        assert_eq!(json["prompt"].as_str(), Some("review this change"));
        assert_eq!(json["attachments"][0].as_str(), Some("brief.md"));
        assert_eq!(json["one_shot"].as_bool(), Some(true));
        assert_eq!(json["expects_followup"].as_bool(), Some(false));
        assert_eq!(json["intent"].as_str(), Some("review"));
        assert!(header_value(&request, "authorization").is_none());
        assert!(header_value(&request, HEADER_WORKFLOW_LEASE).is_none());
    }

    #[test]
    fn submit_options_carry_followup_capability_model_and_auto_workflow() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("local test addr");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            let request = read_http_request(&mut stream);
            let response_body = r#"{"task_id":"child-1"}"#;
            write!(
                stream,
                "HTTP/1.1 201 Created\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                response_body.len(),
                response_body
            )
            .expect("write response");
            request
        });

        submit_with_options(
            &format!("http://{addr}"),
            Some("svc"),
            "publish",
            &[],
            SubmitOptions {
                intent: Some("ask"),
                parent_task_id: Some("root-1"),
                parent_capability: Some("root-cap"),
                model: Some("chatgpt-thinking-max"),
                required_app: Some("Example App"),
                connector_intermediate_capability: Some("connector-cap"),
                auto_workflow: Some(false),
                ..SubmitOptions::default()
            },
        )
        .expect("submit succeeds");

        let request = server.join().expect("server thread");
        assert_eq!(
            header_value(&request, HEADER_TASK_CAPABILITY).as_deref(),
            Some("root-cap")
        );
        assert_eq!(
            header_value(&request, HEADER_CONNECTOR_INTERMEDIATE_CAPABILITY).as_deref(),
            Some("connector-cap")
        );
        let body = request.split("\r\n\r\n").nth(1).expect("request has body");
        let json: serde_json::Value = serde_json::from_str(body).expect("request body is json");
        assert_eq!(json["parent_task_id"], "root-1");
        assert_eq!(json["model"], "chatgpt-thinking-max");
        assert_eq!(json["required_app"], "Example App");
        assert_eq!(json["auto_workflow"], false);
    }

    #[test]
    fn submit_sends_service_bearer_and_workflow_lease_when_present() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("local test addr");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            let request = read_http_request(&mut stream);
            let response_body = r#"{"task_id":"task-2","capability":"cap-2"}"#;
            write!(
                stream,
                "HTTP/1.1 201 Created\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                response_body.len(),
                response_body
            )
            .expect("write response");
            request
        });

        let response = submit(
            &format!("http://{addr}"),
            Some("svc-token"),
            Some("lease-token"),
            "implement this",
            &[],
            Some("implement"),
            true,
            None,
        )
        .expect("submit succeeds");
        assert_eq!(response["capability"].as_str(), Some("cap-2"));

        let request = server.join().expect("server thread");
        assert_eq!(
            header_value(&request, "authorization").as_deref(),
            Some("Bearer svc-token")
        );
        assert_eq!(
            header_value(&request, HEADER_WORKFLOW_LEASE).as_deref(),
            Some("lease-token")
        );
    }

    #[test]
    fn submit_sends_workflow_task_id_in_body_when_present_and_omits_it_otherwise() {
        // Present: the bound task id rides the request body (the daemon binds it to the lease).
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("local test addr");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            let request = read_http_request(&mut stream);
            let response_body = r#"{"task_id":"wf-task-z"}"#;
            write!(
                stream,
                "HTTP/1.1 201 Created\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                response_body.len(),
                response_body
            )
            .expect("write response");
            request
        });
        submit(
            &format!("http://{addr}"),
            Some("svc"),
            Some("bound-lease"),
            "implement this",
            &[],
            Some("implement"),
            true,
            Some("wf-task-z"),
        )
        .expect("submit succeeds");
        let request = server.join().expect("server thread");
        let body = request.split("\r\n\r\n").nth(1).expect("request has body");
        let json: serde_json::Value = serde_json::from_str(body).expect("request body is json");
        assert_eq!(json["workflow_task_id"].as_str(), Some("wf-task-z"));

        // Absent: the field is omitted entirely (cooperative path, daemon generates the id).
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("local test addr");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            let request = read_http_request(&mut stream);
            let response_body = r#"{"task_id":"task-9"}"#;
            write!(
                stream,
                "HTTP/1.1 201 Created\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                response_body.len(),
                response_body
            )
            .expect("write response");
            request
        });
        submit(
            &format!("http://{addr}"),
            None,
            None,
            "implement this",
            &[],
            Some("implement"),
            true,
            None,
        )
        .expect("submit succeeds");
        let request = server.join().expect("server thread");
        let body = request.split("\r\n\r\n").nth(1).expect("request has body");
        let json: serde_json::Value = serde_json::from_str(body).expect("request body is json");
        assert!(
            json.get("workflow_task_id").is_none(),
            "workflow_task_id must be omitted when not provided"
        );
    }

    #[test]
    fn ask_submit_omits_workflow_lease() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("local test addr");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            let request = read_http_request(&mut stream);
            let response_body = r#"{"task_id":"ask-1"}"#;
            write!(
                stream,
                "HTTP/1.1 201 Created\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                response_body.len(),
                response_body
            )
            .expect("write response");
            request
        });

        submit(
            &format!("http://{addr}"),
            None,
            None,
            "plain question",
            &[],
            Some("ask"),
            false,
            None,
        )
        .expect("submit succeeds");

        let request = server.join().expect("server thread");
        assert!(header_value(&request, HEADER_WORKFLOW_LEASE).is_none());
        let body = request.split("\r\n\r\n").nth(1).expect("request has body");
        let json: serde_json::Value = serde_json::from_str(body).expect("request body is json");
        assert_eq!(json["one_shot"].as_bool(), Some(false));
        assert_eq!(json["expects_followup"].as_bool(), Some(true));
    }

    #[test]
    fn poll_result_sends_capability_and_service_bearer() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("local test addr");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            let request = read_http_request(&mut stream);
            let response_body = r#"{"status":"done","result_text":"ok"}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                response_body.len(),
                response_body
            )
            .expect("write response");
            request
        });

        let result = poll_result(
            &format!("http://{addr}"),
            Some("svc-token"),
            Some("cap-token"),
            "task-1",
            Instant::now() + Duration::from_secs(5),
        )
        .expect("poll succeeds");
        assert_eq!(result["status"].as_str(), Some("done"));

        let request = server.join().expect("server thread");
        assert_eq!(
            header_value(&request, "authorization").as_deref(),
            Some("Bearer svc-token")
        );
        assert_eq!(
            header_value(&request, HEADER_TASK_CAPABILITY).as_deref(),
            Some("cap-token")
        );
    }

    // ---- Phase 1: injectable poll_result_inner (deterministic clock/sleep/fetch) --------------

    #[test]
    fn poll_result_inner_finalizes_on_terminal_status_and_heartbeats_each_wait() {
        let start = Instant::now();
        let clock = std::cell::Cell::new(start);
        let now = || clock.get();
        let sleep = |d: Duration| clock.set(clock.get() + d);
        let idx = std::cell::Cell::new(0usize);
        let statuses = ["waiting", "generating", "done"];
        let fetch = || {
            let i = idx.get();
            idx.set(i + 1);
            let status = statuses[i.min(statuses.len() - 1)];
            Ok(json!({
                "status": status,
                "result_text": (status == "done").then_some("answer"),
            }))
        };
        let beats = std::cell::Cell::new(0usize);
        let on_poll = |_status: &str, _elapsed: Duration| beats.set(beats.get() + 1);

        let outcome = poll_result_inner(
            start + Duration::from_secs(100),
            Duration::from_secs(2),
            start,
            now,
            sleep,
            fetch,
            on_poll,
        )
        .expect("poll ok");
        match outcome {
            PollOutcome::Terminal(v) => assert_eq!(v["status"].as_str(), Some("done")),
            other => panic!("expected terminal, got {other:?}"),
        }
        assert_eq!(
            beats.get(),
            2,
            "one heartbeat per non-terminal poll before terminal"
        );
    }

    #[test]
    fn confirmed_error_preserves_original_failure_and_empty_success_is_invalid() {
        let confirmed_error = json!({
            "status": "confirmed",
            "outcome": "error",
            "result_text": null,
            "error_kind": "runner_timeout",
            "error_message": "runner timed out after 90s",
        });
        let error = terminal_result_error(&confirmed_error).expect("confirmed error");
        assert_eq!(error.kind, "runner_timeout");
        assert_eq!(error.message, "runner timed out after 90s");
        assert!(validate_terminal_result(&confirmed_error).is_ok());

        let invalid = validate_terminal_result(&json!({
            "status": "confirmed",
            "outcome": null,
            "result_text": null,
            "error_kind": null,
        }))
        .unwrap_err();
        assert_eq!(invalid.kind, "terminal-result-invalid");

        let legacy_done = json!({
            "status": "done",
            "outcome": null,
            "result_text": "legacy answer",
            "error_kind": null,
            "error_message": null,
        });
        assert!(validate_terminal_result(&legacy_done).is_ok());

        let empty = validate_terminal_result(&json!({
            "status": "done",
            "outcome": "success",
            "result_text": "  ",
        }))
        .unwrap_err();
        assert_eq!(empty.kind, "empty-answer");
    }

    #[test]
    fn terminal_done_retries_until_the_provider_outcome_is_visible() {
        let start = Instant::now();
        let clock = std::cell::Cell::new(start);
        let fetches = std::cell::Cell::new(0_u8);
        let beats = std::cell::Cell::new(0_u8);
        let outcome = poll_result_inner(
            start + Duration::from_secs(30),
            Duration::from_secs(2),
            start,
            || clock.get(),
            |duration| clock.set(clock.get() + duration),
            || {
                let attempt = fetches.get();
                fetches.set(attempt + 1);
                Ok(if attempt == 0 {
                    json!({"status":"done","outcome":null,"result_text":null})
                } else {
                    json!({"status":"done","outcome":"success","result_text":"settled"})
                })
            },
            |status, _elapsed| {
                assert_eq!(status, "finalizing");
                beats.set(beats.get() + 1);
            },
        )
        .expect("settled terminal result");
        match outcome {
            PollOutcome::Terminal(value) => assert_eq!(value["result_text"], "settled"),
            other => panic!("expected terminal, got {other:?}"),
        }
        assert_eq!(fetches.get(), 2);
        assert_eq!(beats.get(), 1);
    }

    #[test]
    fn poll_result_inner_times_out_with_last_status() {
        let start = Instant::now();
        let clock = std::cell::Cell::new(start);
        let now = || clock.get();
        let sleep = |d: Duration| clock.set(clock.get() + d);
        let fetch = || Ok(json!({ "status": "generating" }));

        let outcome = poll_result_inner(
            start + Duration::from_secs(6),
            Duration::from_secs(2),
            start,
            now,
            sleep,
            fetch,
            |_, _| {},
        )
        .expect("poll ok");
        assert_eq!(
            outcome,
            PollOutcome::TimedOut {
                last_status: "generating".to_string()
            }
        );
    }

    #[test]
    fn poll_result_inner_finalizes_a_near_miss_terminal_at_the_deadline() {
        // The terminal check runs BEFORE the deadline check, so a task that goes terminal on the
        // same poll where the clock reaches the deadline is finalized, not reported as a timeout.
        let start = Instant::now();
        let clock = std::cell::Cell::new(start);
        let now = || clock.get();
        let sleep = |_d: Duration| clock.set(clock.get() + Duration::from_secs(5));
        let idx = std::cell::Cell::new(0usize);
        let fetch = || {
            let i = idx.get();
            idx.set(i + 1);
            Ok(json!({
                "status": if i == 0 { "waiting" } else { "done" },
                "result_text": (i > 0).then_some("answer"),
            }))
        };

        let outcome = poll_result_inner(
            start + Duration::from_secs(5),
            Duration::from_secs(2),
            start,
            now,
            sleep,
            fetch,
            |_, _| {},
        )
        .expect("poll ok");
        assert!(
            matches!(outcome, PollOutcome::Terminal(_)),
            "terminal-at-deadline must finalize, not time out"
        );
    }

    #[test]
    fn poll_result_inner_propagates_a_fetch_error() {
        let start = Instant::now();
        let outcome = poll_result_inner(
            start + Duration::from_secs(10),
            Duration::from_secs(1),
            start,
            Instant::now,
            |_| {},
            || Err(HelperError::new("boom", "daemon-unreachable")),
            |_, _| {},
        );
        assert_eq!(outcome.unwrap_err().kind, "daemon-unreachable");
    }

    #[test]
    fn daemon_http_error_uses_structured_kind_and_message() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("local test addr");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            let request = read_http_request(&mut stream);
            let response_body =
                r#"{"error_kind":"lease-missing","error_message":"workflow lease required"}"#;
            write!(
                stream,
                "HTTP/1.1 403 Forbidden\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                response_body.len(),
                response_body
            )
            .expect("write response");
            request
        });

        let err = submit(
            &format!("http://{addr}"),
            None,
            None,
            "implement this",
            &[],
            Some("implement"),
            true,
            None,
        )
        .unwrap_err();
        assert_eq!(err.kind, "lease-missing");
        assert!(err.message.contains("workflow lease required"));
        assert!(err.message.contains("signing key"));

        let _ = server.join().expect("server thread");
    }

    #[test]
    fn readyz_reports_ready_for_ready_true() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("local test addr");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            let request = read_http_request(&mut stream);
            let response_body = r#"{"ready":true}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                response_body.len(),
                response_body
            )
            .expect("write response");
            request
        });

        assert_eq!(
            readyz(&format!("http://{addr}")),
            crate::daemon::ReadyProbe::Ready
        );
        let request = server.join().expect("server thread");
        assert!(request.starts_with("GET /readyz "));
    }

    #[test]
    fn readyz_reports_not_ready_for_503() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("local test addr");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            let request = read_http_request(&mut stream);
            let response_body = r#"{"ready":false}"#;
            write!(
                stream,
                "HTTP/1.1 503 Service Unavailable\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                response_body.len(),
                response_body
            )
            .expect("write response");
            request
        });

        assert_eq!(
            readyz(&format!("http://{addr}")),
            crate::daemon::ReadyProbe::NotReady
        );
        let _ = server.join().expect("server thread");
    }

    #[test]
    fn readyz_reports_connection_refused_for_closed_port() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let port = listener.local_addr().expect("local test addr").port();
        drop(listener);

        assert_eq!(
            readyz(&format!("http://127.0.0.1:{port}")),
            crate::daemon::ReadyProbe::ConnectionRefused
        );
    }

    #[test]
    fn is_connection_refused_matches_daemon_unreachable_only() {
        assert!(is_connection_refused(&HelperError::new(
            "x",
            "daemon-unreachable"
        )));
        assert!(!is_connection_refused(&HelperError::new(
            "x",
            "daemon-timeout"
        )));
        assert!(!is_connection_refused(&HelperError::new(
            "x",
            "daemon-http-503"
        )));
    }

    #[test]
    fn health_check_error_is_sanitized() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let port = listener.local_addr().expect("local test addr").port();
        drop(listener);
        let err = health_check(&format!("http://127.0.0.1:{port}"), None).unwrap_err();
        assert_eq!(err.kind, "daemon-unreachable");
        assert!(!err.message.contains("127.0.0.1"));
        assert!(!err.message.contains(&port.to_string()));
        assert!(!err.message.contains("/v1/"));
        assert!(!err.message.contains("/healthz"));
        assert!(!err.message.contains("scripts/webai-dispatchd.sh"));
    }

    fn read_http_request(stream: &mut std::net::TcpStream) -> String {
        let mut request = Vec::new();
        let mut chunk = [0_u8; 1024];
        loop {
            let read = stream.read(&mut chunk).expect("read request");
            assert_ne!(read, 0, "client closed before complete request");
            request.extend_from_slice(&chunk[..read]);
            if request_complete(&request) {
                return String::from_utf8(request).expect("request is utf8");
            }
        }
    }

    fn request_complete(request: &[u8]) -> bool {
        let Some(header_end) = request.windows(4).position(|window| window == b"\r\n\r\n") else {
            return false;
        };
        let headers = String::from_utf8_lossy(&request[..header_end]);
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        request.len() >= header_end + 4 + content_length
    }

    fn header_value(request: &str, header: &str) -> Option<String> {
        request.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case(header)
                .then(|| value.trim().to_string())
        })
    }
}
