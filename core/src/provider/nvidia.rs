use super::{Provider, ProviderError, ProviderKind, ProviderRunRequest, ProviderRunResult};
use crate::nvidia::agent::{Agent, AgentConfig};
use crate::nvidia::keypool::NvidiaKeySource;
use crate::nvidia::throttle::KeyThrottle;
use crate::nvidia::upstream::{
    extract_openai_text, Args, NvidiaUpstream, ReqwestTransport, Transport,
};
use crate::session::SessionRecord;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Map as JsonMap, Value as JsonValue};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::SystemTime;
use tracing::warn;

pub const DEFAULT_NVIDIA_BASE_URL: &str = "https://integrate.api.nvidia.com/v1";

#[derive(Debug, Clone)]
pub struct NvidiaProviderOptions {
    pub nvidia_key_file: Option<PathBuf>,
    pub nvidia_env_path: PathBuf,
    pub per_key_rpm: u32,
    pub max_concurrency: u32,
    pub retry_max_seconds: u64,
    pub request_timeout_seconds: u64,
    pub agent_roots: Vec<PathBuf>,
    pub agent_max_tool_iterations: u32,
}

impl Default for NvidiaProviderOptions {
    fn default() -> Self {
        Self {
            nvidia_key_file: None,
            nvidia_env_path: PathBuf::from("~/.webai-dispatch/nvidia.env"),
            per_key_rpm: 40,
            max_concurrency: 8,
            retry_max_seconds: 120,
            request_timeout_seconds: 600,
            agent_roots: Vec::new(),
            agent_max_tool_iterations: 8,
        }
    }
}

#[derive(Clone)]
pub struct NvidiaProvider {
    model_store: Arc<NvidiaModelStore>,
    key_source: NvidiaKeySource,
    per_key_rpm: u32,
    max_concurrency: u32,
    retry_max_seconds: u64,
    request_timeout_seconds: u64,
    transport: Arc<dyn Transport>,
    throttle: Arc<RwLock<Option<ThrottleBundle>>>,
    agent: Agent,
}

#[derive(Debug)]
struct ThrottleBundle {
    keys: Vec<String>,
    throttle: Arc<KeyThrottle>,
}

impl std::fmt::Debug for NvidiaProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NvidiaProvider")
            .field("model_store", &self.model_store)
            .field("key_source", &self.key_source)
            .field("per_key_rpm", &self.per_key_rpm)
            .field("max_concurrency", &self.max_concurrency)
            .field("retry_max_seconds", &self.retry_max_seconds)
            .field("request_timeout_seconds", &self.request_timeout_seconds)
            .field("agent_enabled", &self.agent.enabled())
            .finish_non_exhaustive()
    }
}

impl NvidiaProvider {
    pub fn new(model_store: NvidiaModelStore, options: NvidiaProviderOptions) -> Self {
        Self::with_transport(model_store, options, Arc::new(ReqwestTransport::new()))
    }

    pub fn with_transport(
        model_store: NvidiaModelStore,
        options: NvidiaProviderOptions,
        transport: Arc<dyn Transport>,
    ) -> Self {
        Self {
            model_store: Arc::new(model_store),
            key_source: NvidiaKeySource::new(options.nvidia_env_path, options.nvidia_key_file),
            per_key_rpm: options.per_key_rpm,
            max_concurrency: options.max_concurrency.max(1),
            retry_max_seconds: options.retry_max_seconds,
            request_timeout_seconds: options.request_timeout_seconds.max(1),
            transport,
            throttle: Arc::new(RwLock::new(None)),
            agent: Agent::new(AgentConfig {
                roots: options.agent_roots,
                max_tool_iterations: options.agent_max_tool_iterations,
            }),
        }
    }

    pub fn model_store(&self) -> Arc<NvidiaModelStore> {
        self.model_store.clone()
    }

    pub async fn complete(
        &self,
        prompt: &str,
        model: Option<&str>,
    ) -> Result<ProviderRunResult, ProviderError> {
        let model_entry = self.model_store.resolve(model)?;
        let upstream = self.upstream_for(&model_entry)?;
        let args = completion_args(&model_entry, prompt);
        let text = if self.agent.enabled() {
            self.agent.run(&upstream, args).await?
        } else {
            let payload = upstream.create_completion(args).await?;
            extract_openai_text(&payload)?
        };
        Ok(ProviderRunResult {
            model_id: Some(model_entry.model_id.clone()),
            text,
            out_dir: None,
        })
    }

    fn upstream_for(
        &self,
        model_entry: &NvidiaModelEntry,
    ) -> Result<NvidiaUpstream, ProviderError> {
        Ok(NvidiaUpstream::new(
            model_entry.effective_base_url(),
            self.throttle()?,
            self.request_timeout_seconds,
            self.retry_max_seconds,
            self.transport.clone(),
        ))
    }

    fn throttle(&self) -> Result<Arc<KeyThrottle>, ProviderError> {
        let keys = self.key_source.load_keys()?;
        {
            let guard = self
                .throttle
                .read()
                .expect("nvidia throttle cache lock poisoned");
            if let Some(bundle) = guard.as_ref().filter(|bundle| bundle.keys == keys) {
                return Ok(bundle.throttle.clone());
            }
        }
        let mut guard = self
            .throttle
            .write()
            .expect("nvidia throttle cache lock poisoned");
        if let Some(bundle) = guard.as_ref().filter(|bundle| bundle.keys == keys) {
            return Ok(bundle.throttle.clone());
        }
        let throttle = Arc::new(KeyThrottle::new(
            keys.clone(),
            self.per_key_rpm,
            self.max_concurrency,
        )?);
        *guard = Some(ThrottleBundle {
            keys,
            throttle: throttle.clone(),
        });
        Ok(throttle)
    }
}

#[async_trait]
impl Provider for NvidiaProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Nvidia
    }

    async fn run(
        &self,
        _session: &SessionRecord,
        request: ProviderRunRequest,
    ) -> Result<ProviderRunResult, ProviderError> {
        self.complete(&request.prompt, request.model.as_deref())
            .await
    }
}

#[derive(Debug)]
pub struct NvidiaModelStore {
    path: PathBuf,
    cache: RwLock<Option<LoadedModels>>,
}

impl NvidiaModelStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            cache: RwLock::new(None),
        }
    }

    pub fn path(&self) -> &PathBuf {
        &self.path
    }

    /// Reload the model store from disk. The nvidia-models.toml file is OPTIONAL — nvidia is an
    /// opt-in lane the daemon tolerates as absent both at startup and at request time. An operator
    /// `/v1/reload` must therefore NOT error merely because the file is absent: it clears the cache
    /// and returns `Ok`. A genuine nvidia request still surfaces the missing-config error at request
    /// time via `resolve` / `load_if_needed`, so "absent is fine" here matches the request-time
    /// contract rather than relaxing it.
    pub fn reload(&self) -> Result<(), ProviderError> {
        *self
            .cache
            .write()
            .expect("nvidia model cache lock poisoned") = None;
        // Tolerate ONLY a genuinely absent model file, and decide that from the CAUSE of the
        // failing file operation — a real `io::ErrorKind::NotFound` while stat-ing/reading the
        // model path — never from a post-error existence re-check. Keying "absent -> Ok" off the
        // path's existence AFTER the error is a TOCTOU bug: a parse / permission / ENOTDIR / other
        // IO failure followed by the file being deleted would be wrongly swallowed as "absent".
        // `load_from_disk` classifies the failure at the point it happens, so only a NotFound on
        // the model file itself is tolerated and every other error surfaces even if the file
        // vanishes immediately afterwards. "Absent is fine" still matches the request-time
        // contract (a real request surfaces the missing-config error via `resolve`).
        match self.load_from_disk() {
            Ok(()) | Err(LoadError::MissingFile(_)) => Ok(()),
            Err(LoadError::Other(err)) => Err(err),
        }
    }

    pub fn resolve(&self, alias_or_model: Option<&str>) -> Result<NvidiaModelEntry, ProviderError> {
        self.load_if_needed()?;
        let guard = self.cache.read().expect("nvidia model cache lock poisoned");
        let loaded = guard
            .as_ref()
            .ok_or_else(|| ProviderError::ModelConfig("model cache not loaded".to_string()))?;
        if let Some(requested) = alias_or_model.filter(|value| !value.trim().is_empty()) {
            return loaded
                .models
                .iter()
                .find(|entry| entry.alias == requested || entry.model_id == requested)
                .cloned()
                .ok_or_else(|| {
                    ProviderError::ModelConfig(format!(
                        "unknown NVIDIA model alias/id {requested:?} in {}",
                        self.path.display()
                    ))
                });
        }
        loaded
            .models
            .iter()
            .find(|entry| entry.default)
            .or_else(|| loaded.models.first())
            .cloned()
            .ok_or_else(|| {
                ProviderError::ModelConfig(format!(
                    "no NVIDIA models configured in {}",
                    self.path.display()
                ))
            })
    }

    fn load_if_needed(&self) -> Result<(), ProviderError> {
        self.load_from_disk()
            .map_err(LoadError::into_provider_error)
    }

    /// Load the model file into the cache if it is stale, classifying any failure by its CAUSE so
    /// callers (notably `reload`) can decide whether it is tolerable. Only an actual
    /// `io::ErrorKind::NotFound` while stat-ing or reading the model path becomes
    /// `LoadError::MissingFile`; parse errors, permission errors, ENOTDIR, and every other IO
    /// failure become `LoadError::Other`. The classification is fixed at the point the operation
    /// fails, so it can never be falsified by the file's existence changing afterwards.
    fn load_from_disk(&self) -> Result<(), LoadError> {
        let metadata = match fs::metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(source) => {
                let missing = source.kind() == io::ErrorKind::NotFound
                    && missing_path_has_directory_ancestor(&self.path);
                let err = ProviderError::ModelConfig(format!(
                    "failed to stat {}: {source}",
                    self.path.display()
                ));
                return Err(if missing {
                    LoadError::MissingFile(err)
                } else {
                    LoadError::Other(err)
                });
            }
        };
        let mtime = metadata.modified().ok();
        {
            let guard = self.cache.read().expect("nvidia model cache lock poisoned");
            if guard
                .as_ref()
                .map(|cached| cached.mtime == mtime)
                .unwrap_or(false)
            {
                return Ok(());
            }
        }
        let mut guard = self
            .cache
            .write()
            .expect("nvidia model cache lock poisoned");
        if guard
            .as_ref()
            .map(|cached| cached.mtime == mtime)
            .unwrap_or(false)
        {
            return Ok(());
        }
        let content = match fs::read_to_string(&self.path) {
            Ok(content) => content,
            Err(source) => {
                return Err(
                    if source.kind() == io::ErrorKind::NotFound
                        && missing_path_has_directory_ancestor(&self.path)
                    {
                        LoadError::MissingFile(ProviderError::from(source))
                    } else {
                        LoadError::Other(ProviderError::from(source))
                    },
                );
            }
        };
        let parsed: NvidiaModelsFile = toml::from_str(&content)
            .map_err(|source| LoadError::Other(ProviderError::from(source)))?;
        let loaded =
            LoadedModels::from_file(parsed, mtime, &self.path).map_err(LoadError::Other)?;
        *guard = Some(loaded);
        Ok(())
    }
}

fn missing_path_has_directory_ancestor(path: &Path) -> bool {
    let mut current = path.parent();
    while let Some(parent) = current {
        match fs::metadata(parent) {
            Ok(metadata) => return metadata.is_dir(),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                current = parent.parent();
            }
            Err(_) => return false,
        }
    }
    true
}

/// Why a model-file load attempt failed, classified at the point of the failing operation so a
/// caller can decide whether the failure is tolerable. Only `MissingFile` (a genuine
/// `io::ErrorKind::NotFound` while stat-ing/reading the model path) may be treated as "absent";
/// every other failure is a real error that must always surface — even if the file is deleted
/// immediately after the failing operation.
#[derive(Debug)]
enum LoadError {
    /// The model file itself was not found (`NotFound` from `fs::metadata` / `fs::read_to_string`
    /// on `self.path`). The ONLY failure `reload` tolerates as an absent (optional) file.
    MissingFile(ProviderError),
    /// Any other failure: a non-NotFound IO error (permission, ENOTDIR, ...), a TOML parse error,
    /// or a semantic validation error. Must always surface.
    Other(ProviderError),
}

impl LoadError {
    fn into_provider_error(self) -> ProviderError {
        match self {
            LoadError::MissingFile(err) | LoadError::Other(err) => err,
        }
    }
}

#[derive(Debug, Clone)]
struct LoadedModels {
    mtime: Option<SystemTime>,
    models: Vec<NvidiaModelEntry>,
}

impl LoadedModels {
    fn from_file(
        parsed: NvidiaModelsFile,
        mtime: Option<SystemTime>,
        path: &Path,
    ) -> Result<Self, ProviderError> {
        if parsed.models.is_empty() {
            return Err(ProviderError::ModelConfig(format!(
                "{} must contain at least one [[models]] entry",
                path.display()
            )));
        }
        let mut aliases = HashSet::new();
        let mut defaults = 0_usize;
        for entry in &parsed.models {
            if entry.alias.trim().is_empty() {
                return Err(ProviderError::ModelConfig(format!(
                    "{} contains a model with an empty alias",
                    path.display()
                )));
            }
            if entry.model_id.trim().is_empty() {
                return Err(ProviderError::ModelConfig(format!(
                    "{} contains model alias {:?} with an empty model_id",
                    path.display(),
                    entry.alias
                )));
            }
            if entry.base_url_trimmed().is_none() && entry.router_url_trimmed().is_some() {
                warn!(
                    path = %path.display(),
                    alias = ?entry.alias,
                    "model alias uses deprecated router_url; rename it to base_url"
                );
            }
            if !aliases.insert(entry.alias.clone()) {
                return Err(ProviderError::ModelConfig(format!(
                    "{} contains duplicate NVIDIA model alias {:?}",
                    path.display(),
                    entry.alias
                )));
            }
            if entry.default {
                defaults += 1;
            }
        }
        if defaults > 1 {
            return Err(ProviderError::ModelConfig(format!(
                "{} contains more than one default NVIDIA model",
                path.display()
            )));
        }
        Ok(Self {
            mtime,
            models: parsed.models,
        })
    }
}

#[derive(Debug, Deserialize)]
struct NvidiaModelsFile {
    #[serde(default)]
    models: Vec<NvidiaModelEntry>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct NvidiaModelEntry {
    pub alias: String,
    pub model_id: String,
    pub base_url: Option<String>,
    pub router_url: Option<String>,
    pub max_tokens: u32,
    pub default: bool,
    pub reasoning_effort: Option<String>,
    pub thinking_param: Option<String>,
    pub thinking: Option<bool>,
    pub emit_thinking: Option<bool>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub extra_body: toml::map::Map<String, toml::Value>,
}

impl Default for NvidiaModelEntry {
    fn default() -> Self {
        Self {
            alias: String::new(),
            model_id: String::new(),
            base_url: None,
            router_url: None,
            max_tokens: 4096,
            default: false,
            reasoning_effort: None,
            thinking_param: None,
            thinking: None,
            emit_thinking: None,
            temperature: None,
            top_p: None,
            extra_body: toml::map::Map::new(),
        }
    }
}

impl NvidiaModelEntry {
    pub fn effective_base_url(&self) -> String {
        self.base_url_trimmed()
            .or_else(|| self.router_url_trimmed())
            .unwrap_or(DEFAULT_NVIDIA_BASE_URL)
            .to_string()
    }

    fn base_url_trimmed(&self) -> Option<&str> {
        self.base_url
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    fn router_url_trimmed(&self) -> Option<&str> {
        self.router_url
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    fn resolved_extra_body(&self) -> JsonMap<String, JsonValue> {
        let mut out = JsonMap::new();
        for (key, value) in &self.extra_body {
            out.insert(key.clone(), toml_to_json(value));
        }
        if let Some(reasoning_effort) = self.reasoning_effort.as_deref() {
            out.insert("reasoning_effort".to_string(), json!(reasoning_effort));
        }
        if let (Some(param), Some(enabled)) = (self.thinking_param.as_deref(), self.thinking) {
            let mut kwargs = match out.remove("chat_template_kwargs") {
                Some(JsonValue::Object(map)) => map,
                _ => JsonMap::new(),
            };
            kwargs.insert(param.to_string(), json!(enabled));
            out.insert(
                "chat_template_kwargs".to_string(),
                JsonValue::Object(kwargs),
            );
        }
        if let Some(emit_thinking) = self.emit_thinking {
            out.insert("emit_thinking".to_string(), json!(emit_thinking));
        }
        out
    }
}

fn completion_args(model_entry: &NvidiaModelEntry, prompt: &str) -> Args {
    let mut body = JsonMap::new();
    body.insert("model".to_string(), json!(model_entry.model_id.clone()));
    body.insert("max_tokens".to_string(), json!(model_entry.max_tokens));
    body.insert(
        "messages".to_string(),
        json!([{ "role": "user", "content": prompt }]),
    );
    if let Some(temperature) = model_entry.temperature {
        body.insert("temperature".to_string(), json!(temperature));
    }
    if let Some(top_p) = model_entry.top_p {
        body.insert("top_p".to_string(), json!(top_p));
    }
    let extra_body = model_entry.resolved_extra_body();
    if !extra_body.is_empty() {
        body.insert("extra_body".to_string(), JsonValue::Object(extra_body));
    }
    body
}

fn toml_to_json(value: &toml::Value) -> JsonValue {
    match value {
        toml::Value::String(value) => json!(value),
        toml::Value::Integer(value) => json!(value),
        toml::Value::Float(value) => json!(value),
        toml::Value::Boolean(value) => json!(value),
        toml::Value::Datetime(value) => json!(value.to_string()),
        toml::Value::Array(values) => JsonValue::Array(values.iter().map(toml_to_json).collect()),
        toml::Value::Table(values) => {
            let mut map = JsonMap::new();
            for (key, nested) in values {
                map.insert(key.clone(), toml_to_json(nested));
            }
            JsonValue::Object(map)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{NvidiaModelStore, NvidiaProvider, NvidiaProviderOptions, DEFAULT_NVIDIA_BASE_URL};
    use axum::{http::HeaderMap, routing::post, Json, Router};
    use serde_json::{json, Value as JsonValue};
    use std::fs;
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;
    use uuid::Uuid;

    #[tokio::test]
    async fn posts_openai_request_shape_and_parses_text_response() {
        let captured: Arc<Mutex<Option<JsonValue>>> = Arc::new(Mutex::new(None));
        let captured_for_handler = captured.clone();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |headers: HeaderMap, Json(body): Json<JsonValue>| {
                let captured = captured_for_handler.clone();
                async move {
                    assert_eq!(
                        headers
                            .get("authorization")
                            .and_then(|value| value.to_str().ok()),
                        Some("Bearer local-key")
                    );
                    *captured.lock().expect("capture lock poisoned") = Some(body);
                    Json(json!({
                        "id": "chatcmpl_mock",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": "hi from mock kimi" },
                            "finish_reason": "stop"
                        }]
                    }))
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dir =
            std::env::temp_dir().join(format!("webai-dispatch-nvidia-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let models_path = dir.join("nvidia-models.toml");
        let env_path = dir.join("nvidia.env");
        fs::write(&env_path, "NVAPI_KEYS=local-key\n").unwrap();
        fs::write(
            &models_path,
            format!(
                r#"
[[models]]
alias = "kimi"
model_id = "moonshotai/kimi-k2.6"
base_url = "http://{addr}/v1"
max_tokens = 123
default = true
thinking_param = "thinking"
thinking = true

[models.extra_body]
foo = "bar"
"#
            ),
        )
        .unwrap();

        let provider = NvidiaProvider::new(
            NvidiaModelStore::new(models_path),
            NvidiaProviderOptions {
                nvidia_env_path: env_path,
                ..NvidiaProviderOptions::default()
            },
        );
        let result = provider.complete("Say hi", Some("kimi")).await.unwrap();
        assert_eq!(result.text, "hi from mock kimi");
        assert_eq!(result.model_id.as_deref(), Some("moonshotai/kimi-k2.6"));

        let body = captured
            .lock()
            .expect("capture lock poisoned")
            .clone()
            .unwrap();
        assert_eq!(body["model"], json!("moonshotai/kimi-k2.6"));
        assert_eq!(body["max_tokens"], json!(123));
        assert_eq!(body["messages"][0]["role"], json!("user"));
        assert_eq!(body["messages"][0]["content"], json!("Say hi"));
        assert_eq!(body["stream"], json!(false));
        assert_eq!(body["foo"], json!("bar"));
        assert_eq!(body["chat_template_kwargs"]["thinking"], json!(true));
        assert!(body.get("extra_body").is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn resolves_default_model_and_migrates_legacy_router_url() {
        let dir = std::env::temp_dir().join(format!("webai-model-store-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let models_path = dir.join("nvidia-models.toml");
        fs::write(
            &models_path,
            r#"
[[models]]
alias = "legacy"
model_id = "legacy/model"
router_url = "http://127.0.0.1:9000/v1"
default = true

[[models]]
alias = "modern"
model_id = "modern/model"
base_url = "https://example.test/v1/"
"#,
        )
        .unwrap();

        let store = NvidiaModelStore::new(models_path);
        let default = store.resolve(None).unwrap();
        assert_eq!(default.alias, "legacy");
        assert_eq!(default.effective_base_url(), "http://127.0.0.1:9000/v1");
        let modern = store.resolve(Some("modern")).unwrap();
        assert_eq!(modern.effective_base_url(), "https://example.test/v1/");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn reload_tolerates_a_missing_models_file() {
        // The nvidia-models.toml file is optional (nvidia is an opt-in lane). A `/v1/reload` must not
        // error just because the file is absent — it clears the cache and returns Ok. A real nvidia
        // request still surfaces the missing-config error at request time via `resolve`, so the
        // request-time contract is unchanged.
        let dir = std::env::temp_dir().join(format!("webai-nvidia-reload-{}", Uuid::new_v4()));
        let missing = dir.join("nvidia-models.toml");
        assert!(
            !missing.exists(),
            "models file must be absent for this test"
        );

        let store = NvidiaModelStore::new(missing);
        store
            .reload()
            .expect("reload must tolerate a missing nvidia-models.toml");

        // Request-time contract is unchanged: resolving a model with no file present still errors.
        assert!(
            store.resolve(None).is_err(),
            "an actual nvidia request must still surface the missing-config error"
        );
    }

    #[test]
    fn reload_surfaces_a_metadata_error_instead_of_treating_it_as_absent() {
        // A real metadata error must NOT be collapsed into "absent". Here the path's parent
        // component is a regular FILE, so stat-ing the child yields ENOTDIR (a non-NotFound error).
        // `load_from_disk` classifies that by its cause as `LoadError::Other` (not `MissingFile`),
        // so reload surfaces it as Err instead of swallowing it as an absent (optional) file.
        let dir =
            std::env::temp_dir().join(format!("webai-nvidia-reload-enotdir-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create temp dir");
        let blocker = dir.join("blocker");
        fs::write(&blocker, b"not a directory").expect("write blocker file");
        let bad_path = blocker.join("nvidia-models.toml");

        let store = NvidiaModelStore::new(bad_path);
        assert!(
            store.reload().is_err(),
            "a metadata error must surface, not be swallowed as an absent (optional) file"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reload_surfaces_a_parse_error_by_cause_not_by_post_error_existence() {
        // Regression for the reload TOCTOU bug. The old `reload` decided "absent -> Ok" from a
        // post-error `try_exists()`, so a PARSE error followed by the file being deleted before
        // that re-check was wrongly swallowed as `Ok(())`. The fix classifies a load failure by
        // its CAUSE at the point it happens: a parse error is `LoadError::Other` (always surfaced)
        // and only a genuine NotFound while reading the model file is `LoadError::MissingFile`
        // (tolerated). Because the tolerate/surface decision never consults the path AFTER the
        // error, deleting the file in the race window cannot mask a real parse error.
        let dir =
            std::env::temp_dir().join(format!("webai-nvidia-reload-parse-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create temp dir");
        let models_path = dir.join("nvidia-models.toml");
        fs::write(&models_path, "this is = not valid = toml ===\n").expect("write invalid toml");

        let store = NvidiaModelStore::new(models_path.clone());

        // reload surfaces the parse error (does not swallow it as an absent/optional file).
        assert!(
            store.reload().is_err(),
            "reload must surface a parse error, never treat it as an absent (optional) file"
        );

        // The classification is by CAUSE: capture it, then delete the file to emulate the TOCTOU
        // window where the old post-error existence check would have seen "absent". The captured
        // outcome is still `Other` (surfaced) — proving the decision does not depend on the file
        // existing after the error.
        let classified = store.load_from_disk();
        fs::remove_file(&models_path).expect("delete the model file mid-race");
        assert!(
            !models_path.exists(),
            "the model file must be gone for the race"
        );
        assert!(
            matches!(classified, Err(super::LoadError::Other(_))),
            "a parse error must classify by cause as Other (surfaced), not MissingFile: {classified:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_base_url_defaults_to_nvidia_build() {
        let entry = super::NvidiaModelEntry {
            alias: "kimi".to_string(),
            model_id: "moonshotai/kimi-k2.6".to_string(),
            ..Default::default()
        };
        assert_eq!(entry.effective_base_url(), DEFAULT_NVIDIA_BASE_URL);
    }
}
