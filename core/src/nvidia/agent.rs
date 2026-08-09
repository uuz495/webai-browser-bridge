use crate::nvidia::upstream::{first_choice_message, message_content_text, Args, NvidiaUpstream};
use crate::provider::ProviderError;
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Map as JsonMap, Value as JsonValue};
use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

const MAX_GREP_MATCHES: usize = 200;

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub roots: Vec<PathBuf>,
    pub max_tool_iterations: u32,
}

#[derive(Debug, Clone)]
pub struct Agent {
    roots: Vec<PathBuf>,
    max_tool_iterations: u32,
}

#[derive(Debug, Clone)]
struct ToolCall {
    id: String,
    name: String,
    arguments: JsonValue,
}

#[derive(Debug, Deserialize)]
struct ReadArgs {
    path: String,
}

#[derive(Debug, Deserialize)]
struct GlobArgs {
    pattern: String,
}

#[derive(Debug, Deserialize)]
struct GrepArgs {
    pattern: String,
    path: Option<String>,
    glob: Option<String>,
}

impl Agent {
    pub fn new(config: AgentConfig) -> Self {
        Self {
            roots: config.roots,
            max_tool_iterations: config.max_tool_iterations.max(1),
        }
    }

    pub fn enabled(&self) -> bool {
        !self.roots.is_empty()
    }

    pub async fn run(
        &self,
        upstream: &NvidiaUpstream,
        args: Args,
    ) -> Result<String, ProviderError> {
        let mut base_args = args;
        let mut messages = base_args
            .remove("messages")
            .and_then(|value| match value {
                JsonValue::Array(values) => Some(values),
                _ => None,
            })
            .ok_or_else(|| {
                ProviderError::Agent("NVIDIA agent args missing messages".to_string())
            })?;

        for _ in 0..self.max_tool_iterations {
            let mut call_args = base_args.clone();
            call_args.insert("messages".to_string(), JsonValue::Array(messages.clone()));
            call_args.insert("tools".to_string(), JsonValue::Array(tool_schemas()));
            call_args.insert("tool_choice".to_string(), json!("auto"));
            let payload = upstream.create_completion(call_args).await?;
            let message = first_choice_message(&payload)
                .cloned()
                .ok_or(ProviderError::MissingText)?;
            let tool_calls = parse_tool_calls(&message)?;
            if tool_calls.is_empty() {
                return message_content_text(&message);
            }

            let mut assistant_message = message.clone();
            assistant_message
                .entry("role".to_string())
                .or_insert_with(|| json!("assistant"));
            messages.push(JsonValue::Object(assistant_message));
            for tool_call in tool_calls {
                let content = self.execute_tool_value(&tool_call.name, &tool_call.arguments);
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": tool_call.id,
                    "content": content
                }));
            }
        }

        Err(ProviderError::Agent(format!(
            "NVIDIA agent exceeded max_tool_iterations={}",
            self.max_tool_iterations
        )))
    }

    pub fn execute_tool_value(&self, name: &str, arguments: &JsonValue) -> String {
        match self.execute_tool_inner(name, arguments) {
            Ok(value) => value,
            Err(error) => format!("error: {error}"),
        }
    }

    fn execute_tool_inner(&self, name: &str, arguments: &JsonValue) -> Result<String, String> {
        match name {
            "Read" => {
                let args: ReadArgs = serde_json::from_value(arguments.clone())
                    .map_err(|error| format!("invalid Read arguments: {error}"))?;
                self.read(&args.path)
            }
            "Glob" => {
                let args: GlobArgs = serde_json::from_value(arguments.clone())
                    .map_err(|error| format!("invalid Glob arguments: {error}"))?;
                self.glob(&args.pattern).map(|paths| paths.join("\n"))
            }
            "Grep" => {
                let args: GrepArgs = serde_json::from_value(arguments.clone())
                    .map_err(|error| format!("invalid Grep arguments: {error}"))?;
                self.grep(&args)
            }
            other => Err(format!("unknown read-only tool {other:?}")),
        }
    }

    fn read(&self, path: &str) -> Result<String, String> {
        let resolved = self.resolve_existing_path(path)?;
        let metadata = fs::metadata(&resolved)
            .map_err(|error| format!("failed to stat {}: {error}", resolved.display()))?;
        if !metadata.is_file() {
            return Err(format!("{} is not a file", resolved.display()));
        }
        fs::read_to_string(&resolved)
            .map_err(|error| format!("failed to read {}: {error}", resolved.display()))
    }

    fn glob(&self, pattern: &str) -> Result<Vec<String>, String> {
        let roots = self.canonical_roots()?;
        let pattern_path = PathBuf::from(pattern);
        reject_parent_components(&pattern_path)?;
        let mut out = Vec::new();
        if pattern_path.is_absolute() {
            ensure_absolute_pattern_under_roots(pattern, &roots)?;
        }
        for root in &roots {
            for candidate in collect_recursive(root)? {
                let text = if pattern_path.is_absolute() {
                    normalize_path_for_match(&candidate)
                } else {
                    let rel = candidate.strip_prefix(root).unwrap_or(&candidate);
                    normalize_path_for_match(rel)
                };
                if !glob_match(pattern, &text) {
                    continue;
                }
                let Ok(canon) = fs::canonicalize(&candidate) else {
                    continue;
                };
                if !is_within_roots(&canon, &roots) {
                    return Err(format!(
                        "glob match {} resolves outside configured agent_roots as {}",
                        candidate.display(),
                        canon.display()
                    ));
                }
                out.push(display_path(&canon));
            }
        }
        out.sort();
        out.dedup();
        Ok(out)
    }

    fn grep(&self, args: &GrepArgs) -> Result<String, String> {
        let regex = Regex::new(&args.pattern).map_err(|error| format!("invalid regex: {error}"))?;
        let roots = self.canonical_roots()?;
        let mut files = if let Some(glob) = args.glob.as_deref() {
            self.glob_paths(glob, &roots)?
        } else if let Some(path) = args.path.as_deref() {
            let resolved = self.resolve_existing_path(path)?;
            if resolved.is_file() {
                vec![resolved]
            } else if resolved.is_dir() {
                collect_recursive(&resolved)?
                    .into_iter()
                    .filter(|path| path.is_file())
                    .collect()
            } else {
                Vec::new()
            }
        } else {
            let mut paths = Vec::new();
            for root in &roots {
                paths.extend(
                    collect_recursive(root)?
                        .into_iter()
                        .filter(|path| path.is_file()),
                );
            }
            paths
        };
        files.sort();
        files.dedup();

        let mut matches = Vec::new();
        for file in files {
            let Ok(canon) = fs::canonicalize(&file) else {
                continue;
            };
            if !is_within_roots(&canon, &roots) || !canon.is_file() {
                continue;
            }
            let Ok(content) = fs::read_to_string(&canon) else {
                continue;
            };
            for (idx, line) in content.lines().enumerate() {
                if regex.is_match(line) {
                    matches.push(format!("{}:{}:{line}", display_path(&canon), idx + 1));
                    if matches.len() >= MAX_GREP_MATCHES {
                        matches.push(format!("truncated after {MAX_GREP_MATCHES} matches"));
                        return Ok(matches.join("\n"));
                    }
                }
            }
        }
        Ok(matches.join("\n"))
    }

    fn glob_paths(&self, pattern: &str, roots: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
        let pattern_path = PathBuf::from(pattern);
        reject_parent_components(&pattern_path)?;
        if pattern_path.is_absolute() {
            ensure_absolute_pattern_under_roots(pattern, roots)?;
        }
        let mut out = Vec::new();
        for root in roots {
            for candidate in collect_recursive(root)? {
                let text = if pattern_path.is_absolute() {
                    normalize_path_for_match(&candidate)
                } else {
                    let rel = candidate.strip_prefix(root).unwrap_or(&candidate);
                    normalize_path_for_match(rel)
                };
                if !glob_match(pattern, &text) {
                    continue;
                }
                let Ok(canon) = fs::canonicalize(&candidate) else {
                    continue;
                };
                if !is_within_roots(&canon, roots) {
                    return Err(format!(
                        "glob match {} resolves outside configured agent_roots as {}",
                        candidate.display(),
                        canon.display()
                    ));
                }
                out.push(canon);
            }
        }
        Ok(out)
    }

    fn resolve_existing_path(&self, requested: &str) -> Result<PathBuf, String> {
        if requested.trim().is_empty() {
            return Err("path must not be empty".to_string());
        }
        let roots = self.canonical_roots()?;
        let raw = PathBuf::from(requested);
        reject_parent_components(&raw)?;
        if raw.is_absolute() {
            let canon = fs::canonicalize(&raw)
                .map_err(|error| format!("failed to canonicalize {}: {error}", raw.display()))?;
            if is_within_roots(&canon, &roots) {
                return Ok(canon);
            }
            return Err(format!(
                "path {} escapes configured agent_roots",
                raw.display()
            ));
        }

        let mut missing = Vec::new();
        for root in &roots {
            let candidate = root.join(&raw);
            match fs::canonicalize(&candidate) {
                Ok(canon) if is_within_roots(&canon, &roots) => return Ok(canon),
                Ok(canon) => {
                    return Err(format!(
                        "path {} resolves outside configured agent_roots as {}",
                        candidate.display(),
                        canon.display()
                    ));
                }
                Err(error) => missing.push(format!("{}: {error}", candidate.display())),
            }
        }
        Err(format!(
            "path {requested:?} was not found under configured agent_roots ({})",
            missing.join("; ")
        ))
    }

    fn canonical_roots(&self) -> Result<Vec<PathBuf>, String> {
        let mut roots = Vec::new();
        for root in &self.roots {
            let canon = fs::canonicalize(root).map_err(|error| {
                format!(
                    "failed to canonicalize agent root {}: {error}",
                    root.display()
                )
            })?;
            if !canon.is_dir() {
                return Err(format!("agent root {} is not a directory", canon.display()));
            }
            roots.push(canon);
        }
        roots.sort();
        roots.dedup();
        if roots.is_empty() {
            return Err("no agent_roots configured".to_string());
        }
        Ok(roots)
    }
}

fn parse_tool_calls(message: &JsonMap<String, JsonValue>) -> Result<Vec<ToolCall>, ProviderError> {
    let Some(raw_tool_calls) = message.get("tool_calls") else {
        return Ok(Vec::new());
    };
    let Some(tool_calls) = raw_tool_calls.as_array() else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for (index, raw) in tool_calls.iter().enumerate() {
        let id = raw
            .get("id")
            .and_then(JsonValue::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("call_{index}"));
        let Some(function) = raw.get("function").and_then(JsonValue::as_object) else {
            continue;
        };
        let Some(name) = function.get("name").and_then(JsonValue::as_str) else {
            continue;
        };
        let arguments = match function.get("arguments") {
            Some(JsonValue::String(raw_args)) if raw_args.trim().is_empty() => json!({}),
            Some(JsonValue::String(raw_args)) => {
                serde_json::from_str(raw_args).map_err(|error| {
                    ProviderError::Agent(format!("invalid JSON arguments for tool {name}: {error}"))
                })?
            }
            Some(JsonValue::Object(map)) => JsonValue::Object(map.clone()),
            Some(value) => value.clone(),
            None => json!({}),
        };
        out.push(ToolCall {
            id,
            name: name.to_string(),
            arguments,
        });
    }
    Ok(out)
}

fn tool_schemas() -> Vec<JsonValue> {
    vec![
        json!({
            "type": "function",
            "function": {
                "name": "Read",
                "description": "Read a UTF-8 text file inside the configured read-only roots.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Absolute path inside an agent root or path relative to a root." }
                    },
                    "required": ["path"],
                    "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "Glob",
                "description": "List files or directories matching a glob pattern inside the configured read-only roots.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pattern": { "type": "string", "description": "Glob pattern, either root-relative or absolute inside an agent root." }
                    },
                    "required": ["pattern"],
                    "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "Grep",
                "description": "Search files inside the configured read-only roots with a Rust regular expression.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pattern": { "type": "string", "description": "Rust regex pattern to search for." },
                        "path": { "type": "string", "description": "Optional file or directory to search, absolute inside a root or root-relative." },
                        "glob": { "type": "string", "description": "Optional glob limiting files to search." }
                    },
                    "required": ["pattern"],
                    "additionalProperties": false
                }
            }
        }),
    ]
}

fn reject_parent_components(path: &Path) -> Result<(), String> {
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        Err(format!(
            "path {} uses '..' traversal, which is not allowed",
            path.display()
        ))
    } else {
        Ok(())
    }
}

fn is_within_roots(path: &Path, roots: &[PathBuf]) -> bool {
    roots
        .iter()
        .any(|root| path == root || path.starts_with(root))
}

fn ensure_absolute_pattern_under_roots(pattern: &str, roots: &[PathBuf]) -> Result<(), String> {
    let normalized = normalize_str_for_match(pattern);
    if roots
        .iter()
        .map(|root| normalize_path_for_match(root))
        .any(|root| normalized == root || normalized.starts_with(&(root + "/")))
    {
        Ok(())
    } else {
        Err(format!(
            "absolute glob pattern {pattern:?} escapes configured agent_roots"
        ))
    }
}

fn collect_recursive(root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        out.push(path.clone());
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            continue;
        }
        let entries = fs::read_dir(&path)
            .map_err(|error| format!("failed to read directory {}: {error}", path.display()))?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                format!(
                    "failed to read directory entry under {}: {error}",
                    path.display()
                )
            })?;
            stack.push(entry.path());
        }
    }
    Ok(out)
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern = normalize_str_for_match(pattern);
    let text = normalize_str_for_match(text);
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let mut memo = HashMap::new();
    glob_match_inner(&p, &t, 0, 0, &mut memo)
}

fn glob_match_inner(
    pattern: &[char],
    text: &[char],
    pi: usize,
    ti: usize,
    memo: &mut HashMap<(usize, usize), bool>,
) -> bool {
    if let Some(value) = memo.get(&(pi, ti)) {
        return *value;
    }
    let result = if pi == pattern.len() {
        ti == text.len()
    } else if pattern[pi] == '*' {
        let is_globstar = pi + 1 < pattern.len() && pattern[pi + 1] == '*';
        if is_globstar {
            glob_match_inner(pattern, text, pi + 2, ti, memo)
                || (ti < text.len() && glob_match_inner(pattern, text, pi, ti + 1, memo))
        } else {
            glob_match_inner(pattern, text, pi + 1, ti, memo)
                || (ti < text.len()
                    && text[ti] != '/'
                    && glob_match_inner(pattern, text, pi, ti + 1, memo))
        }
    } else if pattern[pi] == '?' {
        ti < text.len() && text[ti] != '/' && glob_match_inner(pattern, text, pi + 1, ti + 1, memo)
    } else {
        ti < text.len()
            && pattern[pi] == text[ti]
            && glob_match_inner(pattern, text, pi + 1, ti + 1, memo)
    };
    memo.insert((pi, ti), result);
    result
}

fn normalize_path_for_match(path: &Path) -> String {
    normalize_str_for_match(&path.to_string_lossy())
}

fn normalize_str_for_match(value: &str) -> String {
    value
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_string()
}

fn display_path(path: &Path) -> String {
    path.to_string_lossy().to_string()
}

#[cfg(test)]
mod tests {
    use super::{glob_match, Agent, AgentConfig};
    use crate::nvidia::throttle::KeyThrottle;
    use crate::nvidia::upstream::{Transport, TransportRequest, UpstreamError};
    use async_trait::async_trait;
    use serde_json::{json, Value as JsonValue};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use uuid::Uuid;

    #[derive(Debug)]
    struct ScriptedTransport {
        calls: Mutex<Vec<JsonValue>>,
        root_file: PathBuf,
    }

    #[async_trait]
    impl Transport for ScriptedTransport {
        async fn send(&self, request: TransportRequest) -> Result<JsonValue, UpstreamError> {
            let mut calls = self.calls.lock().unwrap();
            calls.push(JsonValue::Object(request.args.clone()));
            if calls.len() == 1 {
                Ok(json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": null,
                            "tool_calls": [{
                                "id": "call_read",
                                "type": "function",
                                "function": {
                                    "name": "Read",
                                    "arguments": json!({ "path": self.root_file.to_string_lossy() }).to_string()
                                }
                            }]
                        }
                    }]
                }))
            } else {
                let messages = request
                    .args
                    .get("messages")
                    .and_then(JsonValue::as_array)
                    .unwrap();
                let tool_content = messages
                    .last()
                    .and_then(|value| value.get("content"))
                    .and_then(JsonValue::as_str)
                    .unwrap();
                Ok(json!({
                    "choices": [{ "message": { "role": "assistant", "content": format!("saw: {tool_content}") } }]
                }))
            }
        }
    }

    #[test]
    fn glob_match_supports_basic_wildcards() {
        assert!(glob_match("src/*.rs", "src/lib.rs"));
        assert!(!glob_match("src/*.rs", "src/bin/main.rs"));
        assert!(glob_match("src/**/*.rs", "src/bin/main.rs"));
    }

    #[tokio::test]
    async fn agent_loop_dispatches_read_tool_and_returns_final_text() {
        let dir = std::env::temp_dir().join(format!("webai-agent-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("note.txt");
        fs::write(&file, "fixture content").unwrap();

        let transport = Arc::new(ScriptedTransport {
            calls: Mutex::new(Vec::new()),
            root_file: file.clone(),
        });
        let throttle = Arc::new(KeyThrottle::new(vec!["key".into()], 0, 1).unwrap());
        let upstream = crate::nvidia::upstream::NvidiaUpstream::new(
            "http://nvidia.test/v1".to_string(),
            throttle,
            60,
            2,
            transport,
        );
        let agent = Agent::new(AgentConfig {
            roots: vec![dir.clone()],
            max_tool_iterations: 4,
        });
        let mut args = serde_json::Map::new();
        args.insert("model".to_string(), json!("model"));
        args.insert(
            "messages".to_string(),
            json!([{ "role": "user", "content": "read note" }]),
        );

        let text = agent.run(&upstream, args).await.unwrap();
        assert_eq!(text, "saw: fixture content");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn path_jail_rejects_traversal_outside_and_allows_glob_grep() {
        let dir = std::env::temp_dir().join(format!("webai-jail-{}", Uuid::new_v4()));
        let outside = std::env::temp_dir().join(format!("webai-outside-{}", Uuid::new_v4()));
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(dir.join("src/lib.rs"), "fn answer() {}\n").unwrap();
        fs::write(outside.join("secret.txt"), "secret").unwrap();
        let agent = Agent::new(AgentConfig {
            roots: vec![dir.clone()],
            max_tool_iterations: 1,
        });

        let traversal = agent.execute_tool_value("Read", &json!({ "path": "../secret.txt" }));
        assert!(traversal.contains("error:"));
        let outside_abs = agent.execute_tool_value(
            "Read",
            &json!({ "path": outside.join("secret.txt").to_string_lossy() }),
        );
        assert!(outside_abs.contains("escapes configured agent_roots"));

        let glob = agent.execute_tool_value("Glob", &json!({ "pattern": "src/*.rs" }));
        assert!(glob.contains("lib.rs"));
        let grep =
            agent.execute_tool_value("Grep", &json!({ "pattern": "answer", "glob": "src/*.rs" }));
        assert!(grep.contains("answer"));

        let _ = fs::remove_dir_all(dir);
        let _ = fs::remove_dir_all(outside);
    }

    #[cfg(unix)]
    #[test]
    fn path_jail_rejects_symlink_escape() {
        use std::os::unix::fs::symlink;

        let dir = std::env::temp_dir().join(format!("webai-symlink-root-{}", Uuid::new_v4()));
        let outside = std::env::temp_dir().join(format!("webai-symlink-out-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.txt"), "secret").unwrap();
        symlink(outside.join("secret.txt"), dir.join("escape.txt")).unwrap();

        let agent = Agent::new(AgentConfig {
            roots: vec![dir.clone()],
            max_tool_iterations: 1,
        });
        let result = agent.execute_tool_value("Read", &json!({ "path": "escape.txt" }));
        assert!(result.contains("resolves outside configured agent_roots"));

        let _ = fs::remove_dir_all(dir);
        let _ = fs::remove_dir_all(outside);
    }
}
