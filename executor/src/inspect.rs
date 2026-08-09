//! `webai-inspect` — read an existing authenticated ChatGPT conversation without submitting.

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const INSPECT_MODEL_PROFILE: &str = "chatgpt-read-only-inspect";
const DEFAULT_TIMEOUT_SECONDS: u64 = 90;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Args {
    url: String,
    out_dir: Option<PathBuf>,
    timeout_seconds: u64,
    profile_directory: Option<String>,
    recover_report: Option<String>,
    expected_sha256: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct WorkerContract {
    schema_version: u32,
    worker_id: String,
    profile_directory: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct InspectTask<'a> {
    schema_version: u32,
    task_id: &'a str,
    nonce: &'a str,
    prompt: &'static str,
    model: &'static str,
    model_profile: &'static str,
    result_role: &'static str,
    activity_requirement: &'static str,
    intent: &'static str,
    attachments: Vec<String>,
    tab_nonce: &'a str,
    parent_conversation_url: &'a str,
    keep_open: bool,
    created_at: String,
    timeout_seconds: u64,
    required_worker_id: &'a str,
    required_profile_directory: &'a str,
    required_report_name: Option<&'a str>,
    report_download_dir: Option<String>,
    recovery_report_sha256: Option<&'a str>,
}

fn state_dir() -> Result<PathBuf, String> {
    crate::home::data_dir()
        .ok_or_else(|| "could not resolve the current user's home directory".to_string())
}

fn canonical_conversation_url(raw: &str) -> Result<String, String> {
    let value = raw.trim();
    let pattern = Regex::new(
        r"(?i)^https://chatgpt\.com/(?:c/[a-z0-9-]+|g/g-p-[a-z0-9_-]+/c/[a-z0-9-]+)/?(?:[?#].*)?$",
    )
    .expect("static conversation URL regex");
    if !pattern.is_match(value) {
        return Err("--url must be a canonical ChatGPT conversation URL".to_string());
    }
    Ok(value
        .split(['?', '#'])
        .next()
        .unwrap_or(value)
        .trim_end_matches('/')
        .to_string())
}

fn parse_args(values: Vec<String>) -> Result<Args, String> {
    if values
        .iter()
        .any(|value| value == "-h" || value == "--help")
    {
        return Err("help".to_string());
    }
    let mut url = None;
    let mut out_dir = None;
    let mut timeout_seconds = DEFAULT_TIMEOUT_SECONDS;
    let mut profile_directory = None;
    let mut recover_report = None;
    let mut expected_sha256 = None;
    let mut index = 0;
    while index < values.len() {
        match values[index].as_str() {
            "--url" => {
                index += 1;
                url = values.get(index).cloned();
                if url.is_none() {
                    return Err("--url requires a value".to_string());
                }
            }
            "--out-dir" => {
                index += 1;
                out_dir = values.get(index).map(PathBuf::from);
                if out_dir.is_none() {
                    return Err("--out-dir requires a value".to_string());
                }
            }
            "--timeout-seconds" => {
                index += 1;
                timeout_seconds = values
                    .get(index)
                    .ok_or_else(|| "--timeout-seconds requires a value".to_string())?
                    .parse::<u64>()
                    .map_err(|_| "--timeout-seconds must be an integer".to_string())?;
                if !(10..=600).contains(&timeout_seconds) {
                    return Err("--timeout-seconds must be between 10 and 600".to_string());
                }
            }
            "--profile-directory" => {
                index += 1;
                profile_directory = values.get(index).cloned();
                if profile_directory.is_none() {
                    return Err("--profile-directory requires a value".to_string());
                }
            }
            "--recover-report" => {
                index += 1;
                recover_report = values.get(index).cloned();
                if recover_report.is_none() {
                    return Err("--recover-report requires a value".to_string());
                }
            }
            "--expected-sha256" => {
                index += 1;
                expected_sha256 = values.get(index).map(|value| value.to_ascii_lowercase());
                if expected_sha256.is_none() {
                    return Err("--expected-sha256 requires a value".to_string());
                }
            }
            other => return Err(format!("unknown argument: {other}")),
        }
        index += 1;
    }
    let url = canonical_conversation_url(&url.ok_or_else(|| "--url is required".to_string())?)?;
    if let Some(profile) = profile_directory.as_mut() {
        *profile = profile.trim().to_string();
        if profile.is_empty() || profile.len() > 128 || profile.chars().any(char::is_control) {
            return Err("--profile-directory must be a non-empty Chrome profile name".to_string());
        }
    }
    if expected_sha256.is_some() && recover_report.is_none() {
        return Err("--expected-sha256 requires --recover-report".to_string());
    }
    if let Some(name) = recover_report.as_deref() {
        let valid_name = Regex::new(r"(?i)^[A-Za-z0-9][A-Za-z0-9._-]{0,239}\.(?:md|zip)$")
            .expect("static artifact name regex");
        if !valid_name.is_match(name) || name.contains("..") {
            return Err("--recover-report must be a safe Markdown or ZIP basename".to_string());
        }
    }
    if let Some(digest) = expected_sha256.as_deref() {
        let valid_digest = Regex::new(r"^[a-f0-9]{64}$").expect("static SHA-256 regex");
        if !valid_digest.is_match(digest) {
            return Err("--expected-sha256 must be exactly 64 hexadecimal characters".to_string());
        }
    }
    Ok(Args {
        url,
        out_dir,
        timeout_seconds,
        profile_directory,
        recover_report,
        expected_sha256,
    })
}

fn read_worker_contract(path: &Path) -> Result<WorkerContract, String> {
    let contract: WorkerContract = serde_json::from_slice(
        &fs::read(path)
            .map_err(|error| format!("read worker contract {}: {error}", path.display()))?,
    )
    .map_err(|error| format!("invalid worker contract {}: {error}", path.display()))?;
    if contract.schema_version != 1
        || contract.worker_id.trim().is_empty()
        || contract.profile_directory.trim().is_empty()
    {
        return Err(format!(
            "the enrolled WebAI extension worker contract is invalid: {}",
            path.display()
        ));
    }
    Ok(contract)
}

fn resolve_worker_contract(
    bridge: &Path,
    required_profile: Option<&str>,
) -> Result<WorkerContract, String> {
    let legacy = bridge.join("worker-contract.json");
    if required_profile.is_none() {
        return read_worker_contract(&legacy)
            .map_err(|_| format!("no enrolled WebAI extension worker at {}", legacy.display()));
    }

    let required_profile = required_profile.expect("checked above");
    let workers = bridge.join("workers");
    let mut candidates = Vec::new();
    if let Ok(entries) = fs::read_dir(&workers) {
        for entry in entries.flatten() {
            if !entry.path().is_dir() {
                continue;
            }
            for name in ["contract.json", "heartbeat.json"] {
                let path = entry.path().join(name);
                if path.is_file() {
                    candidates.push(path);
                }
            }
        }
    }
    if legacy.is_file() {
        candidates.push(legacy);
    }

    for path in candidates {
        let Ok(contract) = read_worker_contract(&path) else {
            continue;
        };
        if contract
            .profile_directory
            .eq_ignore_ascii_case(required_profile)
        {
            return Ok(contract);
        }
    }
    Err(format!(
        "no enrolled WebAI extension worker for Chrome profile {required_profile:?}"
    ))
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn correlation_id(url: &str, millis: u128) -> String {
    let mut digest = Sha256::new();
    digest.update(url.as_bytes());
    digest.update(millis.to_string().as_bytes());
    digest.update(process::id().to_string().as_bytes());
    hex::encode(digest.finalize())[..32].to_string()
}

fn recovery_download_dir(bridge: &Path, task_id: &str, enabled: bool) -> Option<PathBuf> {
    enabled.then(|| bridge.join("download-staging").join(task_id))
}

fn write_json_atomic(path: &Path, value: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("create {}: {error}", parent.display()))?;
    }
    let temporary = path.with_extension(format!("tmp-{}", process::id()));
    let bytes = serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?;
    fs::write(&temporary, bytes)
        .map_err(|error| format!("write {}: {error}", temporary.display()))?;
    fs::rename(&temporary, path).map_err(|error| format!("publish {}: {error}", path.display()))
}

fn render_markdown(inspection: &Value) -> String {
    let title = inspection["title"]
        .as_str()
        .unwrap_or("ChatGPT conversation inspection");
    let url = inspection["url"].as_str().unwrap_or_default();
    let captured = inspection["capturedAt"].as_str().unwrap_or_default();
    let activity = &inspection["activity"];
    let duration = activity["durationSeconds"]
        .as_f64()
        .map(|value| format!("{value:.0} seconds"))
        .unwrap_or_else(|| "unavailable".to_string());
    let label = activity["label"].as_str().unwrap_or("unavailable");
    let mut output = format!(
        "# {title}\n\n- URL: {url}\n- Captured: {captured}\n- Activity duration: {duration}\n- Activity evidence: {label}\n\n"
    );
    if let Some(lines) = inspection["activityFlyout"]["lines"].as_array() {
        output.push_str("## Activity\n\n");
        for line in lines.iter().filter_map(Value::as_str) {
            output.push_str(&format!("- {line}\n"));
        }
        output.push('\n');
    }
    if let Some(turns) = inspection["turns"].as_array() {
        output.push_str("## Conversation turns\n\n");
        for (index, turn) in turns.iter().enumerate() {
            let role = turn["role"].as_str().unwrap_or("unknown");
            let text = turn["text"].as_str().unwrap_or_default();
            output.push_str(&format!("### {}. {}\n\n{}\n\n", index + 1, role, text));
        }
    }
    output
}

fn run(args: Args) -> Result<PathBuf, String> {
    let state = state_dir()?;
    let bridge = state.join("extension-bridge");
    let contract = resolve_worker_contract(&bridge, args.profile_directory.as_deref())?;

    let millis = now_millis();
    let correlation = correlation_id(&args.url, millis);
    let task_id = format!("inspect-{millis}-{}", &correlation[..12]);
    let nonce = format!("inspect-{correlation}");
    let tab_nonce = format!("tab-{correlation}");
    let pending = bridge.join("pending").join(format!("{task_id}.json"));
    let completed = bridge.join("completed").join(format!("{task_id}.json"));
    let report_download_dir =
        recovery_download_dir(&bridge, &task_id, args.recover_report.is_some());
    let output_dir = args
        .out_dir
        .unwrap_or_else(|| state.join("inspections").join(&task_id));
    fs::create_dir_all(&output_dir)
        .map_err(|error| format!("create {}: {error}", output_dir.display()))?;
    if let Some(path) = report_download_dir.as_deref() {
        let _ = fs::remove_dir_all(path);
        fs::create_dir_all(path).map_err(|error| format!("create {}: {error}", path.display()))?;
    }
    let task = InspectTask {
        schema_version: 1,
        task_id: &task_id,
        nonce: &nonce,
        prompt: "Read-only conversation inspection. Never submit this text.",
        model: INSPECT_MODEL_PROFILE,
        model_profile: INSPECT_MODEL_PROFILE,
        result_role: "read-only-inspection",
        activity_requirement: "not-required",
        intent: if args.recover_report.is_some() {
            "investigate"
        } else {
            "inspect"
        },
        attachments: Vec::new(),
        tab_nonce: &tab_nonce,
        parent_conversation_url: &args.url,
        keep_open: false,
        created_at: millis.to_string(),
        timeout_seconds: args.timeout_seconds,
        required_worker_id: &contract.worker_id,
        required_profile_directory: &contract.profile_directory,
        required_report_name: args.recover_report.as_deref(),
        report_download_dir: report_download_dir
            .as_deref()
            .map(|path| path.to_string_lossy().into_owned()),
        recovery_report_sha256: args.expected_sha256.as_deref(),
    };
    let task_value = serde_json::to_value(task).map_err(|error| error.to_string())?;
    fs::create_dir_all(pending.parent().expect("pending parent"))
        .map_err(|error| format!("create bridge pending directory: {error}"))?;
    write_json_atomic(&pending, &task_value)?;

    let deadline = Instant::now() + Duration::from_secs(args.timeout_seconds);
    while Instant::now() < deadline {
        if completed.exists() {
            let response: Value = serde_json::from_slice(
                &fs::read(&completed).map_err(|error| format!("read completion: {error}"))?,
            )
            .map_err(|error| format!("invalid completion JSON: {error}"))?;
            if response["submitted"].as_bool() != Some(false) {
                return Err("read-only inspection violated its no-submit contract".to_string());
            }
            if response["ok"].as_bool() != Some(true) {
                let profile = response["profileDirectory"]
                    .as_str()
                    .unwrap_or(&contract.profile_directory);
                return Err(format!(
                    "inspection failed on Chrome profile {profile:?} [{}]: {}",
                    response["errorKind"]
                        .as_str()
                        .unwrap_or("extension-task-failed"),
                    response["error"]
                        .as_str()
                        .unwrap_or("unknown extension error")
                ));
            }
            let answer = response["answer"]
                .as_str()
                .ok_or_else(|| "inspection completion has no answer payload".to_string())?;
            let inspection: Value = serde_json::from_str(answer)
                .map_err(|error| format!("inspection payload is invalid JSON: {error}"))?;
            let json_path = output_dir.join("inspection.json");
            write_json_atomic(&json_path, &inspection)?;
            fs::write(
                output_dir.join("inspection.md"),
                render_markdown(&inspection),
            )
            .map_err(|error| format!("write inspection.md: {error}"))?;
            if let Some(report_name) = args.recover_report.as_deref() {
                let staged = inspection["recoveredReport"]["reportPath"]
                    .as_str()
                    .ok_or_else(|| "inspection did not recover the requested report".to_string())?;
                let body = fs::read(staged)
                    .map_err(|error| format!("read recovered report {staged}: {error}"))?;
                if let Some(expected) = args.expected_sha256.as_deref() {
                    let actual = hex::encode(Sha256::digest(&body));
                    if actual != expected {
                        return Err(
                            "recovered report SHA-256 does not match --expected-sha256".to_string()
                        );
                    }
                }
                fs::write(output_dir.join(report_name), body)
                    .map_err(|error| format!("write recovered report: {error}"))?;
            }
            return Ok(json_path);
        }
        thread::sleep(Duration::from_millis(250));
    }
    let _ = fs::remove_file(&pending);
    Err(format!(
        "inspection timed out after {} seconds",
        args.timeout_seconds
    ))
}

fn usage() {
    eprintln!(
        "Usage: webai-inspect --url <ChatGPT conversation URL> [--profile-directory <Chrome profile>] [--out-dir <dir>] [--timeout-seconds 10..600] [--recover-report <name.md|name.zip> [--expected-sha256 <digest>]]"
    );
}

pub fn main(values: Vec<String>) -> i32 {
    let args = match parse_args(values) {
        Ok(args) => args,
        Err(error) if error == "help" => {
            usage();
            return 0;
        }
        Err(error) => {
            usage();
            eprintln!("webai-inspect error: {error}");
            return 2;
        }
    };
    match run(args) {
        Ok(path) => {
            println!("{}", path.display());
            0
        }
        Err(error) => {
            eprintln!("webai-inspect error: {error}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_url_rejects_non_conversation_routes() {
        assert!(canonical_conversation_url("https://chatgpt.com/c/abc-123").is_ok());
        assert!(canonical_conversation_url(
            "https://chatgpt.com/g/g-p-project_123/c/abc-123?model=pro"
        )
        .is_ok());
        assert!(canonical_conversation_url("https://chatgpt.com/share/abc").is_err());
        assert!(canonical_conversation_url("https://example.com/c/abc").is_err());
    }

    #[test]
    fn parse_requires_explicit_url_and_bounds_timeout() {
        assert!(parse_args(vec![]).is_err());
        assert!(parse_args(vec![
            "--url".into(),
            "https://chatgpt.com/c/abc".into(),
            "--timeout-seconds".into(),
            "9".into(),
        ])
        .is_err());
        let parsed =
            parse_args(vec!["--url".into(), "https://chatgpt.com/c/abc?x=1".into()]).unwrap();
        assert_eq!(parsed.url, "https://chatgpt.com/c/abc");
        assert_eq!(parsed.timeout_seconds, DEFAULT_TIMEOUT_SECONDS);
        assert_eq!(parsed.profile_directory, None);
        let profiled = parse_args(vec![
            "--url".into(),
            "https://chatgpt.com/c/abc".into(),
            "--profile-directory".into(),
            " Default ".into(),
        ])
        .unwrap();
        assert_eq!(profiled.profile_directory.as_deref(), Some("Default"));
        assert!(parse_args(vec![
            "--url".into(),
            "https://chatgpt.com/c/abc".into(),
            "--profile-directory".into(),
            " ".into(),
        ])
        .is_err());
        let recovered = parse_args(vec![
            "--url".into(),
            "https://chatgpt.com/c/abc".into(),
            "--recover-report".into(),
            "report.md".into(),
            "--expected-sha256".into(),
            "A".repeat(64),
        ])
        .unwrap();
        assert_eq!(
            recovered.expected_sha256.as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        let recovered_zip = parse_args(vec![
            "--url".into(),
            "https://chatgpt.com/c/abc".into(),
            "--recover-report".into(),
            "REPRODUCTION.zip".into(),
            "--expected-sha256".into(),
            "b".repeat(64),
        ])
        .unwrap();
        assert_eq!(
            recovered_zip.recover_report.as_deref(),
            Some("REPRODUCTION.zip")
        );
        let recovered_without_digest = parse_args(vec![
            "--url".into(),
            "https://chatgpt.com/c/abc".into(),
            "--recover-report".into(),
            "report.md".into(),
        ])
        .unwrap();
        assert_eq!(
            recovered_without_digest.recover_report.as_deref(),
            Some("report.md")
        );
        assert_eq!(recovered_without_digest.expected_sha256, None);
        assert!(parse_args(vec![
            "--url".into(),
            "https://chatgpt.com/c/abc".into(),
            "--recover-report".into(),
            "artifact.exe".into(),
            "--expected-sha256".into(),
            "b".repeat(64),
        ])
        .is_err());
    }

    #[test]
    fn report_recovery_gets_a_task_bound_download_directory() {
        let bridge = Path::new("D:/webai/extension-bridge");
        assert_eq!(
            recovery_download_dir(bridge, "inspect-123", true),
            Some(bridge.join("download-staging").join("inspect-123"))
        );
        assert_eq!(recovery_download_dir(bridge, "inspect-123", false), None);
    }

    #[test]
    fn explicit_profile_resolves_the_matching_pool_worker() {
        let root = std::env::temp_dir().join(format!(
            "webai-inspect-worker-resolution-{}-{}",
            process::id(),
            now_millis()
        ));
        let bridge = root.join("extension-bridge");
        let default_worker = bridge.join("workers").join("worker-default");
        fs::create_dir_all(&default_worker).unwrap();
        fs::write(
            default_worker.join("contract.json"),
            br#"{"schemaVersion":1,"workerId":"worker-default","profileDirectory":"Default"}"#,
        )
        .unwrap();
        fs::write(
            bridge.join("worker-contract.json"),
            br#"{"schemaVersion":1,"workerId":"worker-profile19","profileDirectory":"Profile Test"}"#,
        )
        .unwrap();

        let selected = resolve_worker_contract(&bridge, Some("Default")).unwrap();
        assert_eq!(selected.worker_id, "worker-default");
        assert_eq!(selected.profile_directory, "Default");
        let legacy = resolve_worker_contract(&bridge, None).unwrap();
        assert_eq!(legacy.worker_id, "worker-profile19");

        fs::remove_dir_all(root).unwrap();
    }
}
