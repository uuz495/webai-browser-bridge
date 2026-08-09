use crate::nvidia::throttle::KeyThrottle;
use crate::provider::ProviderError;
// Shared, deadline-aware exponential backoff. Moved to `crate::retry` so the web-lane retry uses
// the identical primitive; the nvidia retry loop below calls it unchanged (byte-identical math).
use crate::retry::backoff_delay;
use async_trait::async_trait;
use reqwest::header::RETRY_AFTER;
use serde_json::{json, Map as JsonMap, Value as JsonValue};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing::{debug, warn};

pub type Args = JsonMap<String, JsonValue>;

const TRANSIENT_STATUSES: &[u16] = &[408, 409, 425, 429, 500, 502, 503, 504];
const DOWNGRADE_EXTRA_BODY_FIELDS: &[&str] =
    &["reasoning_effort", "chat_template_kwargs", "chat_template"];
const DOWNGRADE_TOP_LEVEL_FIELDS: &[&str] = &["parallel_tool_calls"];
pub const MAX_FIELD_DOWNGRADES: u32 = 4;
const MIN_VALUE_MATCH_LEN: usize = 3;

#[derive(Debug, thiserror::Error)]
pub enum UpstreamError {
    #[error("upstream HTTP {status}")]
    Status {
        status: u16,
        body: String,
        retry_after: Option<f64>,
    },
    #[error("upstream {kind}: {message}")]
    Transport {
        kind: TransportErrorKind,
        message: String,
    },
    #[error("upstream JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportErrorKind {
    Timeout,
    Connection,
}

impl std::fmt::Display for TransportErrorKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => f.write_str("timeout"),
            Self::Connection => f.write_str("connection"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct TransportRequest {
    pub base_url: String,
    pub api_key: String,
    pub args: Args,
    pub stream: bool,
    pub timeout_seconds: u64,
}

#[async_trait]
pub trait Transport: Send + Sync {
    async fn send(&self, request: TransportRequest) -> Result<JsonValue, UpstreamError>;
}

#[derive(Debug, Clone)]
pub struct ReqwestTransport {
    client: reqwest::Client,
}

impl ReqwestTransport {
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::new(),
        }
    }
}

impl Default for ReqwestTransport {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Transport for ReqwestTransport {
    async fn send(&self, request: TransportRequest) -> Result<JsonValue, UpstreamError> {
        let url = chat_completions_url(&request.base_url);
        let payload = flatten_extra_body(request.args, request.stream);
        let response = self
            .client
            .post(url)
            .bearer_auth(request.api_key)
            .timeout(Duration::from_secs(request.timeout_seconds.max(1)))
            .json(&JsonValue::Object(payload))
            .send()
            .await
            .map_err(map_reqwest_error)?;
        let status = response.status();
        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_retry_after);
        let body = response.text().await.map_err(map_reqwest_error)?;
        if status.as_u16() != 200 {
            return Err(UpstreamError::Status {
                status: status.as_u16(),
                body,
                retry_after,
            });
        }
        serde_json::from_str(&body).map_err(UpstreamError::Json)
    }
}

#[derive(Clone)]
pub struct NvidiaUpstream {
    base_url: String,
    throttle: Arc<KeyThrottle>,
    timeout_seconds: u64,
    retry_max_seconds: u64,
    retry_base_seconds: f64,
    retry_cap_seconds: f64,
    transport: Arc<dyn Transport>,
}

impl NvidiaUpstream {
    pub fn new(
        base_url: String,
        throttle: Arc<KeyThrottle>,
        timeout_seconds: u64,
        retry_max_seconds: u64,
        transport: Arc<dyn Transport>,
    ) -> Self {
        Self {
            base_url,
            throttle,
            timeout_seconds: timeout_seconds.max(1),
            retry_max_seconds,
            retry_base_seconds: 1.0,
            retry_cap_seconds: 20.0,
            transport,
        }
    }

    pub async fn create_completion(&self, args_in: Args) -> Result<JsonValue, ProviderError> {
        let mut args = args_in;
        let deadline = Instant::now() + Duration::from_secs(self.retry_max_seconds);
        let mut attempt = 0_u32;
        let mut downgrades = 0_u32;
        let mut last_error;

        loop {
            attempt += 1;
            let lease = self.throttle.acquire().await?;
            let request = TransportRequest {
                base_url: self.base_url.clone(),
                api_key: lease.key().value.clone(),
                args: args.clone(),
                stream: false,
                timeout_seconds: self.timeout_seconds,
            };
            let result = self.transport.send(request).await;
            lease.release();

            match result {
                Ok(payload) => return Ok(payload),
                Err(error) => {
                    let retry_after = match error {
                        UpstreamError::Status {
                            status,
                            body,
                            retry_after,
                        } => {
                            if !is_transient_status(status) {
                                if status == 400 && downgrades < MAX_FIELD_DOWNGRADES {
                                    if let Some(downgraded) =
                                        downgrade_args_for_400_text(&body, &args)
                                    {
                                        downgrades += 1;
                                        args = downgraded;
                                        warn!(
                                            downgrade = downgrades,
                                            "nvidia 400 named an injected field; retrying without it"
                                        );
                                        continue;
                                    }
                                }
                                return Err(to_provider_error(UpstreamError::Status {
                                    status,
                                    body,
                                    retry_after,
                                }));
                            }
                            last_error = UpstreamError::Status {
                                status,
                                body,
                                retry_after,
                            };
                            retry_after
                        }
                        UpstreamError::Transport { kind, message } => {
                            last_error = UpstreamError::Transport { kind, message };
                            None
                        }
                        UpstreamError::Json(error) => return Err(ProviderError::Json(error)),
                    };
                    let Some(delay) = backoff_delay(
                        attempt,
                        retry_after,
                        deadline,
                        Instant::now(),
                        self.retry_base_seconds,
                        self.retry_cap_seconds,
                        jitter_fraction(),
                    ) else {
                        break;
                    };
                    debug!(
                        error_kind = error_label(&last_error),
                        backoff_seconds = delay.as_secs_f64(),
                        attempt,
                        "nvidia transient error; backing off before retry"
                    );
                    tokio::time::sleep(delay).await;
                }
            }
        }

        Err(to_provider_error(last_error))
    }
}

pub fn chat_completions_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/chat/completions")
    }
}

pub fn flatten_extra_body(mut args: Args, stream: bool) -> Args {
    let extra_body = args.remove("extra_body");
    args.insert("stream".to_string(), json!(stream));
    if let Some(JsonValue::Object(extra)) = extra_body {
        for (key, value) in extra {
            args.insert(key, value);
        }
    }
    args
}

pub fn extract_openai_text(payload: &JsonValue) -> Result<String, ProviderError> {
    let Some(message) = first_choice_message(payload) else {
        return Err(ProviderError::MissingText);
    };
    message_content_text(message)
}

pub fn first_choice_message(payload: &JsonValue) -> Option<&JsonMap<String, JsonValue>> {
    payload
        .get("choices")
        .and_then(JsonValue::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))
        .and_then(JsonValue::as_object)
}

pub fn message_content_text(message: &JsonMap<String, JsonValue>) -> Result<String, ProviderError> {
    match message.get("content") {
        Some(JsonValue::String(text)) if !text.is_empty() => Ok(text.clone()),
        Some(JsonValue::Array(parts)) => {
            let chunks: Vec<String> = parts
                .iter()
                .filter_map(|part| {
                    part.get("text")
                        .and_then(JsonValue::as_str)
                        .map(ToString::to_string)
                })
                .collect();
            if chunks.is_empty() {
                Err(ProviderError::MissingText)
            } else {
                Ok(chunks.join("\n"))
            }
        }
        _ => Err(ProviderError::MissingText),
    }
}

pub fn downgrade_args_for_400(error: &UpstreamError, args: &Args) -> Option<Args> {
    let text = match error {
        UpstreamError::Status { body, .. } => body.to_lowercase(),
        other => other.to_string().to_lowercase(),
    };
    downgrade_args_for_400_text(&text, args)
}

pub fn downgrade_args_for_400_text(error_text: &str, args: &Args) -> Option<Args> {
    let text = error_text.to_lowercase();
    let extra_body = args.get("extra_body").and_then(JsonValue::as_object);

    if let Some(extra_body) = extra_body {
        for field in DOWNGRADE_EXTRA_BODY_FIELDS {
            let Some(value) = extra_body.get(*field) else {
                continue;
            };
            let mut named = text.contains(field) || value_named_in_text(value, &text);
            if !named && *field == "chat_template_kwargs" {
                if let Some(nested) = value.as_object() {
                    named = nested.keys().any(|key| text.contains(&key.to_lowercase()))
                        || nested
                            .values()
                            .any(|value| value_named_in_text(value, &text));
                }
            }
            if named {
                let mut new_args = args.clone();
                let mut new_extra = extra_body.clone();
                new_extra.remove(*field);
                if new_extra.is_empty() {
                    new_args.remove("extra_body");
                } else {
                    new_args.insert("extra_body".to_string(), JsonValue::Object(new_extra));
                }
                return Some(new_args);
            }
        }
    }

    for field in DOWNGRADE_TOP_LEVEL_FIELDS {
        let Some(value) = args.get(*field) else {
            continue;
        };
        if text.contains(field) || value_named_in_text(value, &text) {
            let mut new_args = args.clone();
            new_args.remove(*field);
            return Some(new_args);
        }
    }

    None
}

fn is_transient_status(status: u16) -> bool {
    TRANSIENT_STATUSES.contains(&status)
}

fn value_named_in_text(value: &JsonValue, text: &str) -> bool {
    if value.is_boolean() {
        return false;
    }
    let token = match value {
        JsonValue::String(value) => value.trim().to_lowercase(),
        JsonValue::Number(value) => value.to_string().trim().to_lowercase(),
        _ => return false,
    };
    token.len() >= MIN_VALUE_MATCH_LEN && text.contains(&token)
}

fn parse_retry_after(value: &str) -> Option<f64> {
    value
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
        .map(|value| value.max(0.0))
}

fn map_reqwest_error(error: reqwest::Error) -> UpstreamError {
    if error.is_timeout() {
        UpstreamError::Transport {
            kind: TransportErrorKind::Timeout,
            message: error.to_string(),
        }
    } else {
        UpstreamError::Transport {
            kind: TransportErrorKind::Connection,
            message: error.to_string(),
        }
    }
}

fn to_provider_error(error: UpstreamError) -> ProviderError {
    match error {
        UpstreamError::Status { status, body, .. } => ProviderError::RouterStatus { status, body },
        UpstreamError::Transport { kind, message } => match kind {
            TransportErrorKind::Timeout => ProviderError::RouterStatus {
                status: 504,
                body: format!("NVIDIA upstream timeout: {message}"),
            },
            TransportErrorKind::Connection => ProviderError::RouterStatus {
                status: 502,
                body: format!("NVIDIA upstream connection error: {message}"),
            },
        },
        UpstreamError::Json(error) => ProviderError::Json(error),
    }
}

fn error_label(error: &UpstreamError) -> String {
    match error {
        UpstreamError::Status { status, .. } => format!("HTTP {status}"),
        UpstreamError::Transport { kind, .. } => kind.to_string(),
        UpstreamError::Json(_) => "json".to_string(),
    }
}

fn jitter_fraction() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| f64::from(duration.subsec_nanos() % 10_000) / 10_000.0)
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::{
        chat_completions_url, downgrade_args_for_400_text, extract_openai_text, flatten_extra_body,
        Args, NvidiaUpstream, Transport, TransportRequest, UpstreamError, MAX_FIELD_DOWNGRADES,
    };
    use crate::nvidia::throttle::KeyThrottle;
    use async_trait::async_trait;
    use serde_json::{json, Map as JsonMap, Value as JsonValue};
    use std::sync::{Arc, Mutex};

    fn args_with_extra(extra: JsonValue) -> Args {
        let mut args = JsonMap::new();
        args.insert("model".to_string(), json!("m"));
        args.insert("extra_body".to_string(), extra);
        args
    }

    #[test]
    fn url_builder_targets_chat_completions() {
        assert_eq!(
            chat_completions_url("https://integrate.api.nvidia.com/v1/"),
            "https://integrate.api.nvidia.com/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_url("http://127.0.0.1:8000"),
            "http://127.0.0.1:8000/chat/completions"
        );
    }

    #[test]
    fn flattens_extra_body_like_openai_sdk() {
        let mut args = args_with_extra(json!({
            "reasoning_effort": "max",
            "chat_template_kwargs": { "thinking": true }
        }));
        args.insert("max_tokens".to_string(), json!(10));
        let payload = flatten_extra_body(args, false);
        assert_eq!(payload.get("stream"), Some(&json!(false)));
        assert_eq!(payload.get("reasoning_effort"), Some(&json!("max")));
        assert_eq!(
            payload.get("chat_template_kwargs"),
            Some(&json!({ "thinking": true }))
        );
        assert!(!payload.contains_key("extra_body"));
    }

    #[test]
    fn downgrades_400_by_extra_body_field_name() {
        let args = args_with_extra(json!({
            "reasoning_effort": "max",
            "chat_template_kwargs": { "thinking": true }
        }));
        let downgraded =
            downgrade_args_for_400_text("unknown field reasoning_effort", &args).unwrap();
        let extra = downgraded.get("extra_body").unwrap().as_object().unwrap();
        assert!(!extra.contains_key("reasoning_effort"));
        assert!(extra.contains_key("chat_template_kwargs"));
    }

    #[test]
    fn downgrades_400_by_extra_body_scalar_value() {
        let args = args_with_extra(json!({ "reasoning_effort": "max" }));
        let downgraded = downgrade_args_for_400_text("value max is unsupported", &args).unwrap();
        assert!(!downgraded.contains_key("extra_body"));
    }

    #[test]
    fn downgrades_400_by_nested_kwargs_key_or_value() {
        let args = args_with_extra(json!({
            "chat_template_kwargs": { "thinking": true, "mode": "deep" },
            "chat_template": "abc"
        }));
        let by_key = downgrade_args_for_400_text("unsupported thinking", &args).unwrap();
        assert!(!by_key
            .get("extra_body")
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("chat_template_kwargs"));

        let by_value = downgrade_args_for_400_text("mode deep is invalid", &args).unwrap();
        assert!(!by_value
            .get("extra_body")
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("chat_template_kwargs"));
    }

    #[test]
    fn downgrades_top_level_and_respects_cap_constant() {
        let mut args = JsonMap::new();
        args.insert("parallel_tool_calls".to_string(), json!("auto"));
        let downgraded =
            downgrade_args_for_400_text("parallel_tool_calls unsupported", &args).unwrap();
        assert!(!downgraded.contains_key("parallel_tool_calls"));
        assert_eq!(MAX_FIELD_DOWNGRADES, 4);
    }

    // NOTE: `backoff_delay` and its dedicated unit test moved to `crate::retry` (Stage L) so the
    // web-lane retry can share the identical primitive; the nvidia retry loop above still calls it
    // unchanged. The behavior is covered by `retry::tests::backoff_honors_retry_after_jitter_cap_and_deadline`.

    #[derive(Debug)]
    struct AlwaysDowngradeTransport {
        calls: Mutex<Vec<JsonValue>>,
    }

    #[async_trait]
    impl Transport for AlwaysDowngradeTransport {
        async fn send(&self, request: TransportRequest) -> Result<JsonValue, UpstreamError> {
            let mut calls = self.calls.lock().unwrap();
            let body = match calls.len() {
                0 => "reasoning_effort rejected",
                1 => "chat_template_kwargs rejected",
                2 => "chat_template rejected",
                3 => "parallel_tool_calls rejected",
                _ => "still bad",
            };
            calls.push(JsonValue::Object(request.args));
            Err(UpstreamError::Status {
                status: 400,
                body: body.to_string(),
                retry_after: None,
            })
        }
    }

    #[tokio::test]
    async fn create_completion_caps_400_field_downgrades() {
        let transport = Arc::new(AlwaysDowngradeTransport {
            calls: Mutex::new(Vec::new()),
        });
        let throttle = Arc::new(KeyThrottle::new(vec!["key".to_string()], 0, 1).unwrap());
        let upstream = NvidiaUpstream::new(
            "http://nvidia.test/v1".to_string(),
            throttle,
            60,
            120,
            transport.clone(),
        );
        let mut args = args_with_extra(json!({
            "reasoning_effort": "max",
            "chat_template_kwargs": { "thinking": true },
            "chat_template": "template"
        }));
        args.insert("parallel_tool_calls".to_string(), json!("auto"));

        let err = upstream.create_completion(args).await.unwrap_err();
        assert!(err.to_string().contains("still bad"));
        assert_eq!(transport.calls.lock().unwrap().len(), 5);
    }

    #[test]
    fn parses_openai_response_text() {
        let payload = json!({
            "choices": [{ "message": { "role": "assistant", "content": "hello" } }]
        });
        assert_eq!(extract_openai_text(&payload).unwrap(), "hello");
    }
}
