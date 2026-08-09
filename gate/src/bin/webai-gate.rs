use gate::disclosure::{render_disclosure, DisclosureManifest};
use gate::download::{classify_download_verification, parse_download_manifest};
use gate::model_trust::{
    classify_answer_trust_params, model_self_report_ok, TrustParams, DEFAULT_MIN_ANSWER_CHARS,
};
use gate::path_within_roots;
use gate::secret::redact_text;
use gate::upload::{validate_upload_source_ext, UploadReason};
use gate::{
    pack_archive, pack_archive_with_content_policy, verify_archive_upload_with_content_policy,
    ArchiveContentPolicy, PackFailureReason, PackRequest,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::env;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

fn read_json() -> Result<Value, String> {
    let mut input = String::new();
    io::stdin()
        .read_to_string(&mut input)
        .map_err(|err| format!("failed to read stdin: {err}"))?;
    serde_json::from_str(&input).map_err(|err| format!("invalid JSON stdin: {err}"))
}

fn write_json(value: &Value) -> Result<(), String> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, value)
        .map_err(|err| format!("failed to encode JSON: {err}"))?;
    stdout
        .write_all(b"\n")
        .map_err(|err| format!("failed to write stdout: {err}"))
}

#[derive(Debug, Deserialize)]
struct ScanUploadInput {
    path: String,
    #[serde(default)]
    allow_large: bool,
    #[serde(default)]
    allow_binary: bool,
    #[serde(default)]
    allow_secret_like: bool,
    // Set by the runner ONLY after it has verified the live destination tab is a temporary
    // chat (is_temporary_chat_url). Skips the secret-CONTENT/name/path checks (a temp chat is
    // not persisted or trained on) while binary/size/symlink/excluded-dir still apply. Distinct
    // from allow_secret_like (an explicit owner override).
    #[serde(default)]
    skip_secret_for_temp_chat: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PackArchiveInput {
    root: String,
    members: Vec<String>,
    out: String,
}

#[derive(Debug, Deserialize)]
struct ModelTrustInput {
    answer: String,
    elapsed_s: f64,
    min_hard_s: Option<f64>,
    min_soft_s: Option<f64>,
    // Retained for input compatibility and diagnostics; ignored by the live timing-only verdict.
    min_chars: Option<u64>,
    // Retained for input compatibility and diagnostics; ignored by the live timing-only verdict.
    #[serde(default)]
    require_self_report: bool,
    // Retained for input compatibility and diagnostics; ignored by the live timing-only verdict.
    min_body_chars: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct VerifyDownloadInput {
    reply_text: Option<String>,
    expected: Option<String>,
    actual: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RedactInput {
    text: String,
}

#[derive(Debug, Deserialize)]
struct DiscloseInput {
    manifest: DisclosureManifest,
    url: String,
    #[serde(default)]
    zipped: bool,
}

#[derive(Debug, Deserialize)]
struct PathCheckInput {
    path: String,
    roots: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct VerifyArchiveInput {
    path: String,
    #[serde(default)]
    allow_secret_like: bool,
}

#[derive(Debug, Serialize)]
struct CliError<'a> {
    error: &'a str,
}

fn parse<T: for<'de> Deserialize<'de>>(value: Value) -> Result<T, String> {
    serde_json::from_value(value).map_err(|err| format!("invalid command input: {err}"))
}

fn upload_reason_label(reason: &UploadReason) -> &'static str {
    match reason {
        UploadReason::NotRegularFile => "not-regular-file",
        UploadReason::Symlink => "symlink",
        UploadReason::ExcludedDirectory => "excluded-directory",
        UploadReason::Archive => "archive",
        UploadReason::SecretName => "secret-name",
        UploadReason::SecretPath => "secret-path",
        UploadReason::TooLarge => "too-large",
        UploadReason::Binary => "binary",
        UploadReason::NonUtf8 => "non-utf8",
        UploadReason::SecretContent => "secret-content",
        UploadReason::SecretScanOverflow => "secret-scan-overflow",
        UploadReason::Io => "io",
    }
}

fn pack_reason_label(reason: &PackFailureReason) -> &'static str {
    match reason {
        PackFailureReason::MemberCountExceeded => "member-count-exceeded",
        PackFailureReason::EmptyName => "empty-name",
        PackFailureReason::AbsoluteName => "absolute-name",
        PackFailureReason::DrivePrefix => "drive-prefix",
        PackFailureReason::Traversal => "traversal",
        PackFailureReason::GitPath => "git-path",
        PackFailureReason::ExcludedDirectory => "excluded-directory",
        PackFailureReason::ReservedManifestName => "reserved-manifest-name",
        PackFailureReason::DuplicateName => "duplicate-name",
        PackFailureReason::CaseFoldCollision => "case-fold-collision",
        PackFailureReason::UnicodeCollision => "unicode-collision",
        PackFailureReason::SecretName => "secret-name",
        PackFailureReason::SecretPath => "secret-path",
        PackFailureReason::Root => "root",
        PackFailureReason::OutputParent => "output-parent",
        PackFailureReason::OutputExists => "output-exists",
        PackFailureReason::Symlink => "symlink",
        PackFailureReason::NotRegularFile => "not-regular-file",
        PackFailureReason::MemberTooLarge => "member-too-large",
        PackFailureReason::TotalUncompressedExceeded => "total-uncompressed-exceeded",
        PackFailureReason::ArchiveCeilingExceeded => "archive-ceiling-exceeded",
        PackFailureReason::SecretContent => "secret-content",
        PackFailureReason::SecretScanOverflow => "secret-scan-overflow",
        PackFailureReason::NonUtf8 => "non-utf8",
        PackFailureReason::Binary => "binary",
        PackFailureReason::Toctou => "toctou",
        PackFailureReason::VerifyFailed => "verify-failed",
        PackFailureReason::Io => "io",
    }
}

fn handle(subcommand: &str, value: Value) -> Result<Value, String> {
    match subcommand {
        "scan-upload" => {
            let input: ScanUploadInput = parse(value)?;
            match validate_upload_source_ext(
                Path::new(&input.path),
                input.allow_large,
                input.allow_binary,
                input.allow_secret_like,
                input.skip_secret_for_temp_chat,
            ) {
                Ok(size) => Ok(json!({ "ok": true, "size": size, "hits": [] })),
                Err(err) => {
                    let reason = upload_reason_label(&err.reason);
                    Ok(json!({
                        "ok": false,
                        "reason": reason,
                        "message": err.message,
                        "hits": err.hits,
                    }))
                }
            }
        }
        "pack-archive" | "pack-project-snapshot" => {
            let input: PackArchiveInput = parse(value)?;
            let request = PackRequest {
                root: PathBuf::from(input.root),
                members: input.members,
                out_path: PathBuf::from(input.out),
            };
            let result = if subcommand == "pack-project-snapshot" {
                pack_archive_with_content_policy(
                    request,
                    ArchiveContentPolicy::SecretSafePreserveBinary,
                )
            } else {
                pack_archive(request)
            };
            match result {
                Ok(result) => Ok(json!({
                    "ok": true,
                    "archive": {
                        "path": result.path,
                        "sha256": result.archive_sha256,
                        "bytes": result.bytes,
                        "member_count": result.member_count,
                        "total_uncompressed": result.total_uncompressed,
                        "manifest": result.manifest,
                    }
                })),
                Err(err) => {
                    let reason = pack_reason_label(&err.reason);
                    Ok(json!({
                        "ok": false,
                        "reason": reason,
                        "member": err.member,
                        "message": err.message,
                        "hits": err.hits,
                    }))
                }
            }
        }
        "verify-archive" => {
            let input: VerifyArchiveInput = parse(value)?;
            match verify_archive_upload_with_content_policy(
                Path::new(&input.path),
                !input.allow_secret_like,
            ) {
                Ok(result) => Ok(json!({
                    "ok": true,
                    "member_count": result.member_count,
                    "total_uncompressed": result.total_uncompressed,
                    "archive_sha256": result.archive_sha256,
                })),
                Err(err) => {
                    let reason = pack_reason_label(&err.reason);
                    Ok(json!({
                        "ok": false,
                        "reason": reason,
                        "member": err.member,
                        "message": err.message,
                        "hits": err.hits,
                    }))
                }
            }
        }
        "model-trust" => {
            let input: ModelTrustInput = parse(value)?;
            let (self_report_ok, claimed) = model_self_report_ok(&input.answer);
            let params = TrustParams {
                min_hard_s: input.min_hard_s.unwrap_or(0.0),
                min_soft_s: input.min_soft_s.unwrap_or(60.0),
                min_chars: input
                    .min_chars
                    .map(|v| v as usize)
                    .unwrap_or(DEFAULT_MIN_ANSWER_CHARS),
                require_self_report: input.require_self_report,
                min_body_chars: input.min_body_chars.map(|v| v as usize),
                legacy_content_checks: false,
            };
            let (verdict, reason) =
                classify_answer_trust_params(&input.answer, input.elapsed_s, &params);
            Ok(json!({
                "verdict": verdict.as_str(),
                "self_report_ok": self_report_ok,
                "claimed": claimed,
                "reason": reason,
            }))
        }
        "verify-download" => {
            let input: VerifyDownloadInput = parse(value)?;
            let mut out = serde_json::Map::new();
            if let Some(reply_text) = input.reply_text {
                out.insert(
                    "entries".to_string(),
                    json!(parse_download_manifest(&reply_text)),
                );
            }
            if input.expected.is_some() || input.actual.is_some() {
                let verdict = classify_download_verification(
                    input.expected.as_deref(),
                    input.actual.as_deref(),
                );
                out.insert("verdict".to_string(), json!(verdict.as_str()));
            }
            Ok(Value::Object(out))
        }
        "redact" => {
            let input: RedactInput = parse(value)?;
            let (redacted, hits) = redact_text(&input.text);
            Ok(json!({ "redacted": redacted, "hits": hits }))
        }
        "disclose" => {
            let input: DiscloseInput = parse(value)?;
            Ok(json!({ "text": render_disclosure(&input.manifest, &input.url, input.zipped) }))
        }
        "path-check" => {
            let input: PathCheckInput = parse(value)?;
            let roots: Vec<PathBuf> = input.roots.into_iter().map(PathBuf::from).collect();
            match path_within_roots(Path::new(&input.path), &roots) {
                Ok(resolved) => Ok(json!({ "ok": true, "resolved": resolved.to_string_lossy() })),
                Err(err) => Ok(json!({ "ok": false, "reason": err.to_string() })),
            }
        }
        other => Err(format!("unknown subcommand: {other}")),
    }
}

fn main() {
    let subcommand = match env::args().nth(1) {
        Some(cmd) => cmd,
        None => {
            let _ = write_json(&json!(CliError { error: "usage: webai-gate <scan-upload|pack-archive|pack-project-snapshot|verify-archive|model-trust|verify-download|redact|disclose|path-check>" }));
            std::process::exit(2);
        }
    };
    let input = match read_json() {
        Ok(value) => value,
        Err(err) => {
            let _ = write_json(&json!({ "error": err }));
            std::process::exit(2);
        }
    };
    match handle(&subcommand, input).and_then(|value| write_json(&value)) {
        Ok(()) => {}
        Err(err) => {
            let _ = write_json(&json!({ "error": err }));
            std::process::exit(2);
        }
    }
}
