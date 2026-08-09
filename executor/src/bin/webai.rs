use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{self, Command, Output};

const HELP: &str = r#"WebAI - one simple entry point for ChatGPT work

Usage:
  webai ask <question> [--project NAME] [--model chat|pro|xhigh] [--app NAME] [--connectors] [--json]
  webai research <task> [webai-research options] [--json]
  webai inspect [webai-inspect options]
  webai implement [webai-implement options]

Defaults:
  ask uses xhigh without connectors. --app NAME binds one Developer Mode App end-to-end.
  Success means answer.md and every declared Markdown/ZIP artifact are verified and published.
  stdout is only the answer; --json returns the stable machine result contract.

Use --debug to expose internal diagnostics.
"#;

#[derive(Debug, Serialize)]
struct PublishedArtifact {
    name: String,
    path: String,
    sha256: String,
    size: u64,
}

#[derive(Debug, Serialize)]
struct PublishedResult {
    status: &'static str,
    task_id: String,
    answer: String,
    answer_path: String,
    task_dir: String,
    attachments: Vec<PublishedArtifact>,
}

#[derive(Debug, Deserialize)]
struct InternalArtifactManifest {
    schema_version: u32,
    task_id: String,
    answer_sha256: String,
    files: Vec<InternalArtifact>,
}

#[derive(Debug, Deserialize)]
struct InternalArtifact {
    name: String,
    sha256: String,
    size: u64,
}

fn main() {
    match run(env::args().skip(1).collect()) {
        Ok(code) => process::exit(code),
        Err(message) => {
            eprintln!("webai: {message}");
            process::exit(2);
        }
    }
}

fn run(mut args: Vec<String>) -> Result<i32, String> {
    if args.is_empty() || contains_help(&args) || args.iter().any(|arg| arg == "help") {
        print!("{HELP}");
        return Ok(0);
    }
    let command_index = args
        .iter()
        .position(|arg| matches!(arg.as_str(), "ask" | "research" | "inspect" | "implement"))
        .ok_or_else(|| "missing or unknown command. Use 'webai --help'.".to_string())?;
    let mut command_args = args.split_off(command_index);
    let command = command_args.remove(0);
    let mut internal_args = args;
    let debug =
        remove_flag(&mut command_args, "--debug") || remove_flag(&mut internal_args, "--debug");
    let json =
        remove_flag(&mut command_args, "--json") || remove_flag(&mut internal_args, "--json");

    match command.as_str() {
        "ask" => {
            let required_artifacts = requested_artifact_names(&command_args);
            internal_args.extend(translate_ask(command_args)?);
            dispatch(
                "webai-ask",
                internal_args,
                debug,
                json,
                "request",
                true,
                required_artifacts,
            )
        }
        "research" => {
            internal_args.extend(command_args);
            dispatch(
                "webai-research",
                internal_args,
                debug,
                json,
                "research task",
                true,
                BTreeSet::new(),
            )
        }
        "inspect" => {
            internal_args.extend(command_args);
            dispatch(
                "webai-inspect",
                internal_args,
                debug,
                json,
                "inspection",
                false,
                BTreeSet::new(),
            )
        }
        "implement" => {
            internal_args.extend(command_args);
            dispatch(
                "webai-implement",
                internal_args,
                debug,
                json,
                "implementation",
                false,
                BTreeSet::new(),
            )
        }
        _ => unreachable!(),
    }
}

fn translate_ask(args: Vec<String>) -> Result<Vec<String>, String> {
    let mut translated = Vec::with_capacity(args.len() + 2);
    let mut explicit_model = false;
    let mut connectors = false;
    let mut app_requested = false;
    let mut index = 0;
    while index < args.len() {
        let value = &args[index];
        if value == "--no-wait" {
            return Err("webai ask always waits for the answer and generated files; use legacy webai-ask for internal asynchronous submission".to_string());
        }
        if value == "--connectors" {
            connectors = true;
            index += 1;
            continue;
        }
        if value == "--app" {
            if args.get(index + 1).is_none() {
                return Err("--app requires a Developer Mode App name".to_string());
            }
            app_requested = true;
            translated.push(value.clone());
            translated.push(args[index + 1].clone());
            index += 2;
            continue;
        }
        if value.starts_with("--app=") {
            app_requested = true;
        }
        if value == "--model" {
            let model = args
                .get(index + 1)
                .ok_or_else(|| "--model requires chat, pro, or xhigh".to_string())?;
            translated.push(model_flag(model)?.to_string());
            explicit_model = true;
            index += 2;
            continue;
        }
        if let Some(model) = value.strip_prefix("--model=") {
            translated.push(model_flag(model)?.to_string());
            explicit_model = true;
            index += 1;
            continue;
        }
        if matches!(value.as_str(), "--chat" | "--pro" | "--xhigh") {
            explicit_model = true;
        }
        translated.push(value.clone());
        index += 1;
    }
    if app_requested && connectors {
        return Err("--app and --connectors cannot be combined until explicit multi-App routing is supported".to_string());
    }
    if !explicit_model {
        translated.push("--xhigh".to_string());
    }
    if !connectors && !translated.iter().any(|arg| arg == "--no-connectors") {
        translated.push("--no-connectors".to_string());
    }
    Ok(translated)
}

fn model_flag(model: &str) -> Result<&'static str, String> {
    match model.to_ascii_lowercase().as_str() {
        "chat" => Ok("--chat"),
        "pro" => Ok("--pro"),
        "xhigh" | "extra-high" | "extra_high" => Ok("--xhigh"),
        _ => Err(format!(
            "unknown model '{model}'. Choose chat, pro, or xhigh."
        )),
    }
}

fn dispatch(
    program: &str,
    args: Vec<String>,
    debug: bool,
    json: bool,
    operation: &str,
    save_answer: bool,
    required_artifacts: BTreeSet<String>,
) -> Result<i32, String> {
    if json && !save_answer {
        return Err("--json is available for synchronous ask and research commands".to_string());
    }
    let executable = sibling_executable(program)?;
    let output = Command::new(&executable)
        .args(&args)
        .output()
        .map_err(|error| format!("could not start {}: {error}", executable.display()))?;
    if output.status.success() {
        let published = if save_answer {
            Some(persist_answer(&output, &required_artifacts)?)
        } else {
            None
        };
        if json {
            let body =
                serde_json::to_vec(published.as_ref().expect("JSON commands publish results"))
                    .map_err(|error| format!("could not serialize result: {error}"))?;
            io::stdout()
                .write_all(&body)
                .and_then(|_| io::stdout().write_all(b"\n"))
                .map_err(|error| format!("could not write result: {error}"))?;
        } else {
            io::stdout()
                .write_all(&output.stdout)
                .map_err(|error| format!("could not write result: {error}"))?;
        }
        return Ok(0);
    }
    if debug {
        write_debug_output(&output)?;
    }
    let detail = concise_error(&output);
    let (code, message) = classify_failure(&detail);
    Err(format!(
        "{operation} failed [{code}]: {message}. Re-run with --debug for details."
    ))
}

fn persist_answer(
    output: &Output,
    required_artifacts: &BTreeSet<String>,
) -> Result<PublishedResult, String> {
    if output.stdout.iter().all(u8::is_ascii_whitespace) {
        return Err("the completed task returned an empty answer".to_string());
    }
    let output_root = env::current_dir()
        .map_err(|error| format!("could not locate the output directory: {error}"))?
        .join("webai-output");
    fs::create_dir_all(&output_root)
        .map_err(|error| format!("could not create {}: {error}", output_root.display()))?;
    let task_id = extract_task_id(&output.stderr)
        .ok_or_else(|| "the internal worker omitted its durable task id".to_string())?;
    let task_root = output_root.join(task_id);
    fs::create_dir_all(&task_root)
        .map_err(|error| format!("could not create {}: {error}", task_root.display()))?;
    let task_answer = task_root.join("answer.md");
    write_with_retry(&task_answer, &output.stdout)?;
    let attachments =
        persist_generated_downloads(task_id, &task_root, &output.stdout, required_artifacts)?;
    let latest_answer = output_root.join("answer.md");
    write_with_retry(&latest_answer, &output.stdout)?;
    let published = PublishedResult {
        status: "success",
        task_id: task_id.to_string(),
        answer: String::from_utf8_lossy(&output.stdout).into_owned(),
        answer_path: latest_answer.to_string_lossy().into_owned(),
        task_dir: task_root.to_string_lossy().into_owned(),
        attachments,
    };
    let result_json = serde_json::to_vec_pretty(&published)
        .map_err(|error| format!("could not serialize published result: {error}"))?;
    write_with_retry(&task_root.join("result.json"), &result_json)?;
    Ok(published)
}

fn persist_generated_downloads(
    task_id: &str,
    task_root: &Path,
    answer: &[u8],
    required_artifacts: &BTreeSet<String>,
) -> Result<Vec<PublishedArtifact>, String> {
    let data_root = env::var_os("WEBAI_DATA_DIR").ok_or_else(|| {
        "WEBAI_DATA_DIR is unavailable; publication cannot be verified".to_string()
    })?;
    let run_root = PathBuf::from(data_root).join("runs").join(task_id);
    let manifest_path = run_root.join("artifact-manifest.json");
    let manifest: InternalArtifactManifest = serde_json::from_slice(
        &fs::read(&manifest_path)
            .map_err(|error| format!("could not read {}: {error}", manifest_path.display()))?,
    )
    .map_err(|error| format!("invalid artifact manifest: {error}"))?;
    if manifest.schema_version != 1 || manifest.task_id != task_id || manifest.files.len() > 8 {
        return Err("artifact manifest identity or limits are invalid".to_string());
    }
    if manifest.answer_sha256 != sha256_hex(answer) {
        return Err("published answer hash does not match the runner manifest".to_string());
    }
    let mut published = Vec::new();
    let mut seen = BTreeSet::new();
    for file in manifest.files {
        if !safe_artifact_name(&file.name) || !seen.insert(file.name.to_ascii_lowercase()) {
            return Err("artifact manifest contains an unsafe or duplicate filename".to_string());
        }
        let source = run_root.join("downloads").join(&file.name);
        let metadata = fs::symlink_metadata(&source)
            .map_err(|error| format!("declared artifact {} is unavailable: {error}", file.name))?;
        let body = fs::read(&source)
            .map_err(|error| format!("could not read declared artifact {}: {error}", file.name))?;
        if !metadata.file_type().is_file()
            || metadata.len() != file.size
            || sha256_hex(&body) != file.sha256
        {
            return Err(format!(
                "declared artifact {} failed size or hash verification",
                file.name
            ));
        }
        let destination_root = task_root.join("attachments");
        fs::create_dir_all(&destination_root)
            .map_err(|error| format!("could not create {}: {error}", destination_root.display()))?;
        let destination = destination_root.join(&file.name);
        copy_with_retry(&source, &destination)?;
        published.push(PublishedArtifact {
            name: file.name,
            path: destination.to_string_lossy().into_owned(),
            sha256: file.sha256,
            size: file.size,
        });
    }
    let published_names = published
        .iter()
        .map(|artifact| artifact.name.to_ascii_lowercase())
        .collect::<BTreeSet<_>>();
    let missing = required_artifacts
        .iter()
        .filter(|name| !published_names.contains(&name.to_ascii_lowercase()))
        .cloned()
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        return Err(format!(
            "required generated artifacts were not delivered: {}",
            missing.join(", ")
        ));
    }
    Ok(published)
}

fn requested_artifact_names(args: &[String]) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for arg in args {
        let mut token = String::new();
        let mut path_qualified = false;
        let mut last_artifact_was_zip = false;
        let mut archive_contents = false;
        for byte in arg.bytes().chain(std::iter::once(b' ')) {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-') {
                token.push(char::from(byte));
            } else {
                if !token.is_empty() {
                    let lower = token.to_ascii_lowercase();
                    if !path_qualified && safe_artifact_name(&token) {
                        if !archive_contents {
                            names.insert(lower.clone());
                        }
                        last_artifact_was_zip = lower.ends_with(".zip");
                    } else {
                        if last_artifact_was_zip
                            && matches!(
                                lower.as_str(),
                                "containing" | "contains" | "including" | "includes"
                            )
                        {
                            archive_contents = true;
                        }
                        last_artifact_was_zip = false;
                    }
                }
                token.clear();
                path_qualified = matches!(byte, b'/' | b'\\');
                if matches!(byte, b';' | b'\n' | b'\r') {
                    archive_contents = false;
                    last_artifact_was_zip = false;
                }
            }
        }
    }
    names
}

fn safe_artifact_name(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    !value.is_empty()
        && value.len() <= 240
        && !value.contains("..")
        && (lower.ends_with(".md") || lower.ends_with(".zip"))
        && value.bytes().enumerate().all(|(index, byte)| {
            byte.is_ascii_alphanumeric() || (index > 0 && matches!(byte, b'.' | b'_' | b'-'))
        })
}

fn sha256_hex(body: &[u8]) -> String {
    format!("{:x}", Sha256::digest(body))
}

fn write_with_retry(path: &Path, body: &[u8]) -> Result<(), String> {
    let mut last_error = None;
    for attempt in 1..=3 {
        match fs::write(path, body) {
            Ok(()) => return Ok(()),
            Err(error) => {
                last_error = Some(error);
                if attempt < 3 {
                    std::thread::sleep(std::time::Duration::from_millis(attempt * 250));
                }
            }
        }
    }
    Err(format!(
        "could not save {} after 3 attempts: {}",
        path.display(),
        last_error.expect("failed write records an error")
    ))
}

fn copy_with_retry(source: &Path, destination: &Path) -> Result<(), String> {
    let mut last_error = None;
    for attempt in 1..=3 {
        match fs::copy(source, destination) {
            Ok(_) => return Ok(()),
            Err(error) => {
                last_error = Some(error);
                if attempt < 3 {
                    std::thread::sleep(std::time::Duration::from_millis(attempt * 250));
                }
            }
        }
    }
    Err(format!(
        "could not save generated artifact {} after 3 attempts: {}",
        destination.display(),
        last_error.expect("failed copy records an error")
    ))
}

fn extract_task_id(stderr: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(stderr).ok()?;
    text.split_whitespace().find_map(|token| {
        let candidate = token
            .trim_matches(|character: char| !character.is_ascii_alphanumeric() && character != '-');
        let suffix = candidate.strip_prefix("task-")?;
        (suffix.len() == 32 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .then_some(candidate)
    })
}

fn sibling_executable(program: &str) -> Result<PathBuf, String> {
    let current = env::current_exe().map_err(|error| format!("cannot locate WebAI: {error}"))?;
    let directory = current
        .parent()
        .ok_or_else(|| "cannot locate the WebAI installation directory".to_string())?;
    let mut path = directory.join(program);
    if cfg!(windows) {
        path.set_extension("exe");
    }
    if !path.is_file() {
        return Err(format!(
            "{} is not installed beside webai; run scripts/setup-windows.ps1 -BuildRelease",
            path.display()
        ));
    }
    Ok(path)
}

fn concise_error(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines = stderr
        .lines()
        .chain(stdout.lines())
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    lines
        .iter()
        .copied()
        .find(|line| line.contains(" error ["))
        .or_else(|| lines.last().copied())
        .unwrap_or("the internal worker returned no diagnostic")
        .to_string()
}

fn classify_failure(detail: &str) -> (&'static str, &'static str) {
    let normalized = detail.to_ascii_lowercase();
    if normalized.contains("bad-args") || normalized.contains("unknown argument") {
        ("invalid_request", "the command options are invalid")
    } else if normalized.contains("artifact")
        || normalized.contains("download")
        || normalized.contains("manifest")
    {
        (
            "artifact_delivery_failed",
            "the answer was not published because generated files could not be verified",
        )
    } else if normalized.contains("duplicate")
        || normalized.contains("submission")
        || normalized.contains("submitted")
    {
        (
            "unsafe_submission_state",
            "the request could not be completed without risking a duplicate submission",
        )
    } else if normalized.contains("project") || normalized.contains("model") {
        (
            "context_unavailable",
            "the requested ChatGPT project or model could not be verified",
        )
    } else if normalized.contains("extension")
        || normalized.contains("worker")
        || normalized.contains("bridge")
        || normalized.contains("daemon-unreachable")
        || normalized.contains("connection refused")
        || normalized.contains("could not connect")
    {
        (
            "service_unavailable",
            "the WebAI browser service is temporarily unavailable",
        )
    } else {
        ("task_failed", "the request could not be completed safely")
    }
}

fn write_debug_output(output: &Output) -> Result<(), String> {
    io::stderr()
        .write_all(&output.stderr)
        .and_then(|_| io::stderr().write_all(&output.stdout))
        .map_err(|error| format!("could not write debug output: {error}"))
}

fn remove_flag(args: &mut Vec<String>, flag: &str) -> bool {
    let present = args.iter().any(|arg| arg == flag);
    args.retain(|arg| arg != flag);
    present
}

fn contains_help(args: &[String]) -> bool {
    args.iter()
        .any(|arg| matches!(arg.as_str(), "-h" | "--help"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_markdown_and_zip_names_become_required_deliverables() {
        let names = requested_artifact_names(&[
            "请生成 ellipse-solution.md 和 ellipse-materials.zip；缺少任一文件都不算完成。"
                .to_string(),
            "--project".to_string(),
            "Research".to_string(),
        ]);
        assert_eq!(
            names,
            BTreeSet::from([
                "ellipse-materials.zip".to_string(),
                "ellipse-solution.md".to_string(),
            ])
        );
    }

    #[test]
    fn required_app_defaults_to_xhigh_and_rejects_legacy_connectors() {
        let translated = translate_ask(vec![
            "hello".to_string(),
            "--app".to_string(),
            "Example App".to_string(),
        ])
        .expect("translate required App ask");
        assert!(translated.iter().any(|v| v == "--xhigh"));
        assert!(translated.iter().any(|v| v == "--no-connectors"));
        assert!(translated
            .windows(2)
            .any(|pair| pair == ["--app", "Example App"]));

        let err = translate_ask(vec![
            "hello".to_string(),
            "--app".to_string(),
            "Example App".to_string(),
            "--connectors".to_string(),
        ])
        .unwrap_err();
        assert!(err.contains("cannot be combined"));
    }

    #[test]
    fn unsafe_or_non_artifact_tokens_are_not_required() {
        let names = requested_artifact_names(&[
            "ignore ../secret.md, report.pdf, .hidden.md and --model=xhigh".to_string(),
        ]);
        assert!(names.is_empty());
    }

    #[test]
    fn files_named_as_archive_contents_are_not_required_as_separate_downloads() {
        let names = requested_artifact_names(&[
            "Create ellipse-solution.md and ellipse-materials.zip containing ellipse-solution.md plus README.md; declare both."
                .to_string(),
        ]);
        assert_eq!(
            names,
            BTreeSet::from([
                "ellipse-materials.zip".to_string(),
                "ellipse-solution.md".to_string(),
            ])
        );
    }

    #[test]
    fn bad_arguments_are_not_misclassified_as_artifact_failures() {
        assert_eq!(
            classify_failure("webai-ask error [bad-args]: unknown argument: --profile"),
            ("invalid_request", "the command options are invalid")
        );
    }

    #[test]
    fn daemon_failures_are_reported_as_temporary_service_unavailability() {
        assert_eq!(
            classify_failure("webai-ask error [daemon-unreachable]: could not connect"),
            (
                "service_unavailable",
                "the WebAI browser service is temporarily unavailable"
            )
        );
    }
}
