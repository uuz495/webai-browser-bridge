use gate::archive::MANIFEST_NAME;
use gate::cookie::{cookie_deletable, cookie_delete_tier, cookie_protected};
use gate::disclosure::{
    is_temporary_chat_url, render_disclosure, DisclosureEntry, DisclosureManifest,
    DisclosureOverrides, UploadedArtifact,
};
use gate::download::{
    chatgpt_interpreter_download_reject_reason, classify_download_verification,
    is_chatgpt_estuary_content_url, is_chatgpt_interpreter_download_url,
    is_files_oaiusercontent_download_url, is_sandbox_mnt_data_href, manifest_entry_by_name,
    parse_download_manifest, safe_download_basename, DownloadManifestEntry, DownloadVerification,
};
use gate::model_trust::{
    classify_answer_trust, classify_answer_trust_params, classify_answer_trust_with,
    classify_self_report, model_self_report_ok, reasoning_duration_seconds, SelfReport,
    TrustParams, TrustVerdict, DEFAULT_MIN_ANSWER_CHARS,
};
use gate::path_within_roots;
use gate::secret::{decoded_basic_auth_spans, redact_text, scan_text_for_secrets, secret_name_hit};
use gate::upload::{
    sha256_file, validate_upload_source, validate_upload_source_ext, MAX_UPLOAD_FILE_BYTES,
};
use gate::{pack_archive, verify_archive_upload, ManifestEntry, PackFailureReason, PackRequest};
use std::collections::HashSet;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

fn frag(parts: &[&str]) -> String {
    parts.concat()
}

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let mut dir = std::env::temp_dir();
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    dir.push(format!(
        "webai_gate_test_{label}_{}_{}",
        std::process::id(),
        id
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn scan_text_status(content: &str, name: &str) -> &'static str {
    let dir = temp_dir("scan");
    let path = dir.join(name);
    fs::write(&path, content).unwrap();
    match validate_upload_source(&path, false, false, false) {
        Ok(_) => "ALLOWED",
        Err(_) => "REJECTED",
    }
}

fn b64(bytes: &[u8]) -> String {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;
    STANDARD.encode(bytes)
}

#[test]
fn secret_shaped_upload_content_is_allowed_globally() {
    assert_eq!(
        scan_text_status(
            &frag(&["GITHUB_TOKEN=", "github_", "pat_", &"A".repeat(30)]),
            "config.txt"
        ),
        "ALLOWED"
    );
    assert_eq!(
        scan_text_status(
            &frag(&[
                "AWS_SECRET_ACCESS_KEY=",
                "wJalrXUtnFEMI/",
                "K7MDENG/",
                "bPxRfiCYEXAMPLEKEY"
            ]),
            "config.txt"
        ),
        "ALLOWED"
    );
    assert_eq!(
        scan_text_status(
            &frag(&["//registry.npmjs.org/:_authToken=", "npm_", &"a".repeat(36)]),
            "config.txt"
        ),
        "ALLOWED"
    );
    assert_eq!(
        scan_text_status(
            &frag(&[
                "DATABASE_URL=",
                "postgres",
                "://user:",
                "supersecretpassword",
                "@db/prod"
            ]),
            "config.txt"
        ),
        "ALLOWED"
    );
    assert_eq!(
        scan_text_status(&frag(&["token: ", "ghp_", &"A".repeat(36)]), "config.txt"),
        "ALLOWED"
    );
    assert_eq!(
        scan_text_status(
            &frag(&["'", "api_key", "': '", &"A".repeat(16), "'"]),
            "config.txt"
        ),
        "ALLOWED"
    );
    assert_eq!(
        scan_text_status(
            &frag(&["\"", "client_secret", "\": \"", &"A".repeat(16), "\""]),
            "config.txt"
        ),
        "ALLOWED"
    );
    assert_eq!(
        scan_text_status(
            &frag(&["Authorization: ", "Bearer ", &"A".repeat(24)]),
            "config.txt"
        ),
        "ALLOWED"
    );
    assert_eq!(
        scan_text_status(
            &frag(&["tok: ", "eyJ", "abcdefgh", ".", "ijklmnop", ".", "sigABC1"]),
            "config.txt"
        ),
        "ALLOWED"
    );
    assert_eq!(
        scan_text_status(
            &frag(&["STRIPE_KEY=", "sk", "_live_", &"A".repeat(20)]),
            "config.txt"
        ),
        "ALLOWED"
    );
    assert_eq!(
        scan_text_status(
            &frag(&["SECRET", "_KEY_BASE=", "0123456789abcdef0123456789abcdef"]),
            "config.txt"
        ),
        "ALLOWED"
    );
    assert_eq!(
        scan_text_status(
            &frag(&["xapp", "-1-", "A0000-111-", "abcdefghij"]),
            "config.txt"
        ),
        "ALLOWED"
    );
    assert_eq!(
        scan_text_status("-----BEGIN PRIVATE KEY-----\nbody\n", "key.txt"),
        "ALLOWED"
    );
    assert_eq!(
        scan_text_status(&frag(&["AIza", &"A".repeat(35)]), "config.txt"),
        "ALLOWED"
    );
    assert_eq!(
        scan_text_status(&frag(&["ya29.", &"A".repeat(20)]), "config.txt"),
        "ALLOWED"
    );
    assert_eq!(
        scan_text_status(
            "_d_secret = m.render_disclosure(manifest, url, False)\n",
            "config.txt"
        ),
        "ALLOWED"
    );
    assert_eq!(
        scan_text_status(
            "SECRET_NAME_RE = re.compile(r'...')\nclient = anthropic.Anthropic()\n",
            "config.txt"
        ),
        "ALLOWED"
    );
    assert_eq!(
        scan_text_status(
            "The auth token is refreshed by the worker each hour.\n",
            "config.txt"
        ),
        "ALLOWED"
    );
}

#[test]
fn secret_name_detection_helpers_remain_but_uploads_are_allowed() {
    assert!(secret_name_hit("/tmp/project/.npmrc"));
    assert!(secret_name_hit("/tmp/project/private.pem"));
    assert!(secret_name_hit("/tmp/project/my-secret-notes"));
    assert!(!secret_name_hit("/tmp/project/notes.md"));
    assert_eq!(scan_text_status("anything\n", ".npmrc"), "ALLOWED");
    assert_eq!(scan_text_status("anything\n", ".netrc"), "ALLOWED");
    assert_eq!(scan_text_status("# notes\n", "notes.md"), "ALLOWED");

    let dir = temp_dir("secret_path");
    let secret_segment = frag(&["api", "_key=", "AKIA", "1234567890ABCDEF"]);
    let nested = dir.join(secret_segment);
    fs::create_dir_all(&nested).unwrap();
    let file = nested.join("harmless.md");
    fs::write(&file, "harmless\n").unwrap();
    assert!(validate_upload_source(&file, false, false, false).is_ok());

    let secret_base = dir.join(format!("{}{}.md", "ghp_", "B".repeat(36)));
    fs::write(&secret_base, "harmless\n").unwrap();
    assert!(validate_upload_source(&secret_base, false, false, false).is_ok());

    let basic_segment = frag(&["Authorization=", "Basic ", &b64(b"a:b")]);
    let basic_dir = dir.join(basic_segment);
    fs::create_dir_all(&basic_dir).unwrap();
    let basic_file = basic_dir.join("harmless.md");
    fs::write(&basic_file, "harmless\n").unwrap();
    assert!(validate_upload_source(&basic_file, false, false, false).is_ok());
}

#[test]
fn is_temporary_chat_url_rejects_persistent_routes_even_with_flag() {
    // Root temp chat: accepted.
    assert!(is_temporary_chat_url(
        "https://chatgpt.com/?temporary-chat=true"
    ));
    assert!(is_temporary_chat_url(
        "https://chatgpt.com/?foo=1&temporary-chat=true"
    ));
    assert!(is_temporary_chat_url(
        "https://chatgpt.com/?temporary-chat=true#ckpt=abc"
    ));
    // PERSISTENT conversation routes with the flag bolted on: REJECTED (review C2) — appending
    // the param does not make a saved conversation ephemeral.
    assert!(!is_temporary_chat_url(
        "https://chatgpt.com/c/abc123?temporary-chat=true"
    ));
    assert!(!is_temporary_chat_url(
        "https://chatgpt.com/g/g-xyz/c/abc?temporary-chat=true"
    ));
    assert!(!is_temporary_chat_url(
        "https://chatgpt.com/share/abc?temporary-chat=true"
    ));
    // Missing/false flag, wrong scheme/host: rejected.
    assert!(!is_temporary_chat_url("https://chatgpt.com/"));
    assert!(!is_temporary_chat_url(
        "https://chatgpt.com/?temporary-chat=false"
    ));
    assert!(!is_temporary_chat_url(
        "http://chatgpt.com/?temporary-chat=true"
    ));
    assert!(!is_temporary_chat_url(
        "https://chatgpt.com.evil.com/?temporary-chat=true"
    ));
    // Scheme is case-insensitive (RFC 3986) — uppercase HTTPS must still be accepted.
    assert!(is_temporary_chat_url(
        "HTTPS://chatgpt.com/?temporary-chat=true"
    ));
    assert!(is_temporary_chat_url(
        "Https://chatgpt.com/?temporary-chat=true"
    ));
}

#[test]
fn global_secret_bypass_keeps_binary_and_size_checks() {
    let dir = temp_dir("temp_chat_skip");

    // Secret-shaped CONTENT: blocked by default, allowed when skip_secret_content is set
    // (a confirmed temporary chat is not persisted or used for training).
    let secret_content = frag(&["API_TOKEN=", &"A".repeat(24)]);
    let content_file = dir.join("brief.md");
    fs::write(&content_file, format!("{secret_content}\n")).unwrap();
    assert!(validate_upload_source_ext(&content_file, false, false, false, false).is_ok());
    assert!(
        validate_upload_source_ext(&content_file, false, false, false, true).is_ok(),
        "temp-chat skip must allow secret-looking content"
    );

    // Secret-shaped FILENAME stays ENFORCED under the temp-chat skip (review C3): the name is
    // copied into the staged MANIFEST.md / upload-manifest.json metadata, which can land outside
    // the temporary chat — so only CONTENT is skipped, not name/path. Only the owner override
    // (allow_secret_like) bypasses the name check.
    let secret_name = dir.join("private.pem");
    fs::write(&secret_name, "harmless\n").unwrap();
    assert!(validate_upload_source_ext(&secret_name, false, false, false, false).is_ok());
    assert!(validate_upload_source_ext(&secret_name, false, false, false, true).is_ok());
    assert!(
        validate_upload_source_ext(&secret_name, false, false, true, false).is_ok(),
        "owner allow_secret_like override DOES bypass the name check"
    );

    // BINARY must STILL be blocked even with the temp-chat skip (not a content-secret check).
    let binary_file = dir.join("blob.bin");
    fs::write(&binary_file, b"API_TOKEN=\x00\x00binary\n").unwrap();
    assert!(
        validate_upload_source_ext(&binary_file, false, false, false, true).is_err(),
        "temp-chat skip must NOT bypass the binary check"
    );

    // SIZE cap must STILL be enforced under the skip.
    let big_file = dir.join("big.txt");
    fs::write(&big_file, vec![b'a'; (MAX_UPLOAD_FILE_BYTES + 1) as usize]).unwrap();
    assert!(
        validate_upload_source_ext(&big_file, false, false, false, true).is_err(),
        "temp-chat skip must NOT bypass the size cap"
    );
}

#[test]
fn authorization_scanner_covers_serializations_and_negatives() {
    let long_basic = "dXNlcjpwYXNzd29yZDEyMzQ=";
    let short_basic = b64(b"u:p");
    let ssws = frag(&["00QCjAl4MlV-", "WPXM-", "1234567890", "HmjFx-vbGua"]);
    let zoho = frag(&["1000.", "ABCDEFGHIJKLMNOP", ".", "abcdefghij1234567890"]);

    let rejected = [
        frag(&["Authorization: ", "Basic ", long_basic]),
        frag(&["Authorization: ", "Token ", &"A".repeat(24)]),
        frag(&["Authorization: ", "ApiKey ", &"A".repeat(24)]),
        frag(&[
            "Proxy-Authorization: ",
            "Basic ",
            "QWxhZGRpbjpvcGVuc2VzYW1l",
        ]),
        frag(&["\"", "Authorization", "\": \"", "Basic ", long_basic, "\""]),
        frag(&["Authorization: '", "ApiKey ", &"A".repeat(24), "'"]),
        frag(&["Authorization: ", "Negotiate ", "YIIZ1234567890abcdefghij"]),
        frag(&["Authorization: ", "NTLM ", "TlRMTVNTUAABAAAAB4IIogAAAAA="]),
        frag(&["Authorization: Basic ", &short_basic]),
        frag(&[
            "headers[\"",
            "Authorization",
            "\"] = \"",
            "Token ",
            &"A".repeat(24),
            "\"",
        ]),
        frag(&[
            "headers.set(\"",
            "Authorization",
            "\", \"",
            "Token ",
            &"A".repeat(24),
            "\")",
        ]),
        frag(&[
            "headers.append(\"",
            "Authorization",
            "\", \"",
            "Basic ",
            &short_basic,
            "\")",
        ]),
        frag(&[
            "headers.add(\"",
            "Authorization",
            "\",\"",
            "Basic ",
            &short_basic,
            "\")",
        ]),
        frag(&[
            "headers.set(\n           \"",
            "Authorization",
            "\",\n           \"",
            "Basic ",
            &short_basic,
            "\"\n)",
        ]),
        frag(&[
            "curl -H ",
            "Authorization",
            ":\\ ",
            "Basic",
            "\\ ",
            &short_basic,
            " https://example.test",
        ]),
        frag(&[
            "[\"",
            "Authorization",
            "\", \"",
            "ApiKey ",
            &"A".repeat(24),
            "\"]",
        ]),
        frag(&[
            "proxy_set_header ",
            "Authorization",
            " \"",
            "Token ",
            &"A".repeat(24),
            "\";",
        ]),
        frag(&["'", "Authorization", "' => '", "Basic ", &short_basic, "'"]),
        frag(&[
            "headers[`",
            "Authorization",
            "`] = `",
            "Basic ",
            &short_basic,
            "`",
        ]),
        frag(&[
            "{\"key\":\"",
            "Authorization",
            "\",\"value\":\"",
            "Token ",
            &"A".repeat(24),
            "\"}",
        ]),
        frag(&[
            "name: ",
            "Authorization",
            "\nvalue: ",
            "Basic ",
            &short_basic,
            "\n",
        ]),
        frag(&[
            "{\"value\":\"",
            "Token ",
            &"A".repeat(24),
            "\",\"key\":\"",
            "Authorization",
            "\"}",
        ]),
        frag(&[
            "value: ",
            "Basic ",
            &short_basic,
            "\nname: ",
            "Authorization",
            "\n",
        ]),
        frag(&["Authorization: SSWS ", &ssws]),
        frag(&["headers.set(\"Authorization\", \"SSWS ", &ssws, "\")"]),
        frag(&["value: SSWS ", &ssws, "\nname: Authorization\n"]),
        frag(&["Authorization: Zoho-oauthtoken ", &zoho]),
        frag(&[
            "headers.set(\"Authorization\", \"Zoho-oauthtoken ",
            &zoho,
            "\")",
        ]),
        frag(&["value: Zoho-oauthtoken ", &zoho, "\nname: Authorization\n"]),
        frag(&[
            "Authorization: AWS4-HMAC-SHA256 Credential=",
            "ASIA",
            "1234567890ABCDEF",
            "/20260608/us-east-1/s3",
        ]),
    ];
    for sample in rejected {
        assert!(
            !scan_text_for_secrets(&sample).is_empty(),
            "expected rejection for {sample:?}"
        );
    }

    let allowed = [
        "The Authorization header is required for this endpoint.\n",
        "The Authorization header uses Basic Authentication scheme.\n",
        "Authorization: Negotiate protocol selected\n",
        "def authorization(): return token  # not a header\n",
        "{\"value\":\"application/json\",\"key\":\"Content-Type\"}\n",
        "value: 42\nname: server_count\n",
        "Authorization: See documentation_for_the_flow\n",
        "Authorization: See documentation.for.the.flow\n",
        "Authorization: Use some-kebab-config-value-here\n",
        "Authorization: Required authentication credentials\n",
        "headers[\"Content-Type\"] = \"application/json\"\n",
        "headers.set(\"Content-Type\", \"application/json\")\n",
        "{\"key\":\"Content-Type\",\"value\":\"application/json\"}\n",
        "headers.set(\"Authorization\", \"Basic Authentication required\")\n",
        "proxy_set_header Authorization \"Basic Authentication required\";\n",
        "if authorization == basic_check_value_here_xyz: pass\n",
        "Authorization: Basic Authentication required\n",
        "WWW-Authenticate: Basic realm=\"example\"\n",
    ];
    for sample in allowed {
        assert!(
            scan_text_for_secrets(sample).is_empty(),
            "expected allow for {sample:?}"
        );
    }
    let no_colon = frag(&["Authorization: Basic ", &b64(b"foobar")]);
    assert!(decoded_basic_auth_spans(&no_colon).is_empty());
}

#[test]
fn redaction_shares_scanner_and_short_basic_decoder() {
    let text = frag(&[
        "see GITHUB_TOKEN=",
        "github_",
        "pat_",
        &"A".repeat(30),
        " and Authorization: Basic ",
        &b64(b"adm:pw"),
        " here",
    ]);
    let (redacted, hits) = redact_text(&text);
    assert!(!hits.is_empty());
    assert!(redacted.contains("here"));
    assert!(scan_text_for_secrets(&redacted).is_empty());
    assert!(decoded_basic_auth_spans(&redacted).is_empty());
}

#[test]
fn upload_validation_size_binary_utf8_and_hash() {
    let dir = temp_dir("upload");
    let ok = dir.join("ok.txt");
    fs::write(&ok, "hello\n").unwrap();
    assert_eq!(validate_upload_source(&ok, false, false, false).unwrap(), 6);
    assert_eq!(
        sha256_file(&ok).unwrap(),
        "5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"
    );

    let bin = dir.join("bin.dat");
    fs::write(&bin, b"abc\0def").unwrap();
    assert!(validate_upload_source(&bin, false, false, false).is_err());
    assert!(validate_upload_source(&bin, false, true, false).is_ok());

    let non_utf8 = dir.join("non_utf8.txt");
    fs::write(&non_utf8, [0xff, 0xfe, 0xfd]).unwrap();
    assert!(validate_upload_source(&non_utf8, false, false, false).is_err());
    assert!(validate_upload_source(&non_utf8, false, true, false).is_ok());

    let excluded_dir = dir.join("node_modules");
    fs::create_dir_all(&excluded_dir).unwrap();
    let excluded = excluded_dir.join("x.txt");
    fs::write(&excluded, "ok\n").unwrap();
    assert!(validate_upload_source(&excluded, false, false, false).is_err());

    let large = dir.join("large.txt");
    fs::write(&large, vec![b'a'; (MAX_UPLOAD_FILE_BYTES + 1) as usize]).unwrap();
    assert!(validate_upload_source(&large, false, false, false).is_err());
    assert!(validate_upload_source(&large, true, false, false).is_ok());
}

#[test]
fn model_self_report_and_trust_cases() {
    assert!(
        !model_self_report_ok(
            "I am GPT-5 mini, a large language model by OpenAI.\n\nI can help..."
        )
        .0
    );
    assert!(model_self_report_ok("Model: GPT-5.6 Pro Standard.\n\nI reviewed...").0);
    assert!(model_self_report_ok("ChatGPT Pro\n\nI reviewed...").0);
    assert!(model_self_report_ok("Model: GPT-5.5 Pro.\n\nI reviewed...").0);
    assert!(model_self_report_ok("I am GPT-5.5 Pro running in Extended mode.\nFindings:").0);
    assert!(!model_self_report_ok("I am GPT-5.5 Instant.\nReview").0);
    assert!(!model_self_report_ok("I'm GPT-4o by OpenAI.\nLet's look").0);
    assert!(!model_self_report_ok("I am GPT-5.\nReview:").0);
    assert!(
        model_self_report_ok("Model: GPT-5.5 Pro.\n\nThe bug is in the mini-batch loader...").0
    );
    assert!(!model_self_report_ok("I have reviewed the checkpoint.\n\n1. Critical findings\n\nThe checkpoint assumes GPT-5.5 Pro Extended, but I am GPT-5 mini. Any assumptions...").0);
    assert!(
        model_self_report_ok("I am reviewing the GPT-4 fallback path in the scanner.\nFindings:").0
    );
    assert!(
        model_self_report_ok(
            "Findings: the runner should reject a GPT-5 mini downgrade in classify.\n"
        )
        .0
    );
    assert!(model_self_report_ok("Model/version: GPT-5.5 Pro.\n\nA bad answer like 'Model: GPT-5.5 Pro Extended. ... but I am GPT-5 mini.' would be a downgrade.").0);
    assert!(model_self_report_ok("I am GPT-5.5 Pro Extended.\n\nThe gate must catch a downgrade admitting “I am GPT-5 mini” a few lines in.").0);
    assert!(!model_self_report_ok("I am ChatGPT, a large language model based on the GPT-5.3-mini model.\n1. Implementation summary").0);
    assert!(!model_self_report_ok("Model identity: ChatGPT, based on GPT-5.3-mini.\n\nI did not complete a reliable sandbox execution.").0);
    assert!(!model_self_report_ok("I am ChatGPT, based on the GPT-4o model.\nHello").0);
    assert!(!model_self_report_ok("I am GPT-5.3.\nReview:").0);
    assert!(model_self_report_ok("Model identity: ChatGPT, based on GPT-5.5 Pro.\nReview").0);
    assert!(model_self_report_ok("Model: GPT-5.5 Pro.\n\nNote: ChatGPT can be served by a model based on GPT-5 mini when the quota is exhausted.").0);

    let pro = "Model: GPT-5.5 Pro.\nReview follows with concrete findings, implementation details, validation evidence, and enough substance to be a plausible review.";
    let mini = "I am GPT-5 mini.\nHelp";
    assert_eq!(
        classify_answer_trust(mini, 20.0, 0.0, 60.0).0,
        TrustVerdict::Suspect
    );
    assert_eq!(
        classify_answer_trust(mini, 60.0, 0.0, 60.0).0,
        TrustVerdict::Ok
    );
    assert_eq!(
        classify_answer_trust("I", 900.0, 0.0, 60.0).0,
        TrustVerdict::Ok
    );
    assert_eq!(
        classify_answer_trust(pro, 59.999, 0.0, 60.0).0,
        TrustVerdict::Suspect
    );
    assert_eq!(
        classify_answer_trust(pro, 60.0, 0.0, 60.0).0,
        TrustVerdict::Ok
    );
    assert_eq!(
        classify_answer_trust(pro, 30.0, 0.0, 0.0).0,
        TrustVerdict::Ok
    );
}

#[test]
fn timing_only_policy_ignores_answer_text_and_uses_the_retry_threshold() {
    let short_pro = "GPT-5.5 Pro\nTCP's three-way handshake syncs sequence numbers and confirms both directions work.";

    // Content, length, and model self-report do not affect the live verdict.
    assert_eq!(
        classify_answer_trust(short_pro, 21.0, 0.0, 60.0).0,
        TrustVerdict::Suspect,
        "an answer below one minute is retried"
    );
    assert_eq!(
        classify_answer_trust_with(short_pro, 60.0, 0.0, 60.0, 8).0,
        TrustVerdict::Ok,
        "an answer at one minute is accepted"
    );
    let short_mini = "I am GPT-5 mini.\nThe handshake syncs sequence numbers.";
    assert_eq!(
        classify_answer_trust_with(short_mini, 90.0, 0.0, 60.0, 8).0,
        TrustVerdict::Ok,
        "self-report is diagnostic only"
    );
    assert_eq!(
        classify_answer_trust_with("x", 90.0, 0.0, 60.0, 80).0,
        TrustVerdict::Ok,
        "length is diagnostic only"
    );
    assert_eq!(DEFAULT_MIN_ANSWER_CHARS, 80);
    assert_eq!(
        classify_answer_trust(short_pro, 21.0, 0.0, 60.0),
        classify_answer_trust_with(short_pro, 21.0, 0.0, 60.0, DEFAULT_MIN_ANSWER_CHARS),
    );
}

#[test]
fn classify_self_report_first_line_only_and_full_label() {
    // Bare/labeled/spoken first-line headers are Target with the FULL label captured.
    assert_eq!(
        classify_self_report("GPT-5.5 Pro\nAnswer."),
        SelfReport::Target("gpt-5.5 pro".into())
    );
    assert!(matches!(
        classify_self_report("GPT-5.6 Pro Standard\nAnswer."),
        SelfReport::Target(_)
    ));
    assert!(matches!(
        classify_self_report("ChatGPT Pro\nAnswer."),
        SelfReport::Target(_)
    ));
    assert!(matches!(
        classify_self_report("**GPT-5.5 Pro Extended**\nAnswer."),
        SelfReport::Target(_)
    ));
    assert!(matches!(
        classify_self_report("Model: GPT-5.5 Pro\nAnswer."),
        SelfReport::Target(_)
    ));
    assert!(matches!(
        classify_self_report("I am GPT-5.5 Pro\nAnswer."),
        SelfReport::Target(_)
    ));
    // Weak qualifier ANYWHERE in the full first-line label wins (review r2 #4).
    assert!(matches!(
        classify_self_report("I am GPT-4o Pro\nAnswer."),
        SelfReport::NonTarget(_)
    ));
    assert!(matches!(
        classify_self_report("This is GPT-5.4 Extended\nAnswer."),
        SelfReport::NonTarget(_)
    ));
    assert!(matches!(
        classify_self_report("GPT-4o\nAnswer over 8 chars here."),
        SelfReport::NonTarget(_)
    ));
    assert!(matches!(
        classify_self_report("I am GPT-5 mini.\nAnswer."),
        SelfReport::NonTarget(_)
    ));
    // Weak qualifiers remain non-target even when a Pro token is also present.
    assert!(matches!(
        classify_self_report("GPT-5.5 Pro mini\nAnswer body."),
        SelfReport::NonTarget(_)
    ));
    // Version numbers are deliberately generic; future releases do not require gate edits.
    assert!(matches!(
        classify_self_report("GPT-5.50 Pro\nAnswer body."),
        SelfReport::Target(_)
    ));
    assert!(matches!(
        classify_self_report("GPT-15.5 Pro\nAnswer body."),
        SelfReport::Target(_)
    ));
    assert!(matches!(
        classify_self_report("GPT-5.6 Standard\nAnswer body."),
        SelfReport::NonTarget(_)
    ));
    // r2 #1: a target claim AFTER the first line does NOT count — first line decides.
    assert_eq!(
        classify_self_report("No.\nI am GPT-5.5 Pro"),
        SelfReport::Absent
    );
    // No claim / prose mention => Absent (NOT a silent OK).
    assert_eq!(
        classify_self_report("The handshake syncs sequence numbers.\nNo model named."),
        SelfReport::Absent
    );
    assert_eq!(
        classify_self_report("GPT-5.5 Pro is the model I recommend.\nMore prose."),
        SelfReport::Absent
    );
}

#[test]
fn ask_params_fail_closed_closes_all_round2_bypasses() {
    let ask = |answer: &str, elapsed: f64| {
        classify_answer_trust_params(
            answer,
            elapsed,
            &TrustParams {
                min_hard_s: 0.0,
                min_soft_s: 0.0,
                min_chars: 8,
                require_self_report: true,
                min_body_chars: Some(1),
                legacy_content_checks: true,
            },
        )
        .0
    };
    // Genuine short/fast Pro with a real body => OK (bare AND labeled headers).
    assert_eq!(
        ask(
            "GPT-5.5 Pro\nIt syncs sequence numbers and confirms both directions.",
            12.0
        ),
        TrustVerdict::Ok
    );
    assert_eq!(
        ask(
            "Model: GPT-5.5 Pro\nThe handshake syncs sequence numbers.",
            12.0
        ),
        TrustVerdict::Ok
    );
    // Missing self-report => REJECT (the original fail-open hole).
    assert_eq!(
        ask(
            "It syncs sequence numbers and confirms both directions work fine.",
            12.0
        ),
        TrustVerdict::Reject
    );
    // Downgrade / pro-word trick => REJECT.
    assert_eq!(
        ask("I am GPT-5 mini.\nIt syncs sequence numbers.", 12.0),
        TrustVerdict::Reject
    );
    assert_eq!(
        ask("I am GPT-4o Pro\nIt syncs sequence numbers.", 12.0),
        TrustVerdict::Reject
    );
    // r2 #1: self-report after line 1 => REJECT (no longer counts).
    assert_eq!(ask("No.\nI am GPT-5.5 Pro", 12.0), TrustVerdict::Reject);
    // r2 #2: header-only via labeled/spoken forms => REJECT (header lines not counted as body).
    assert_eq!(
        ask("Model: GPT-5.5 Pro\nI am GPT-5.5 Pro", 12.0),
        TrustVerdict::Reject
    );
    assert_eq!(ask("GPT-5.5 Pro\n   ", 12.0), TrustVerdict::Reject);
    // r2 #3: zero-width body => REJECT (ZWSP doesn't count as visible body).
    assert_eq!(ask("GPT-5.5 Pro\n\u{200B}", 12.0), TrustVerdict::Reject);
    // r2 #4: over-broad target labels => REJECT (NonTarget).
    assert_eq!(
        ask("GPT-5.5 Pro mini\nIt syncs sequence numbers.", 12.0),
        TrustVerdict::Reject
    );
}

#[test]
fn ask_params_fail_closed_closes_round3_bypasses() {
    let ask = |answer: &str| {
        classify_answer_trust_params(
            answer,
            12.0,
            &TrustParams {
                min_hard_s: 0.0,
                min_soft_s: 0.0,
                min_chars: 8,
                require_self_report: true,
                min_body_chars: Some(1),
                legacy_content_checks: true,
            },
        )
        .0
    };

    // r3 #1: prefix-truncation split. A first line whose target label is followed (far to the
    // right, past the old 1500-char head window) by a weak qualifier must NOT classify as Target.
    // The classifier now matches the COMPLETE first line, sees `...mini`, and rejects as NonTarget.
    let spaced = format!("GPT-5.5 Pro{}mini\nA", " ".repeat(1600));
    assert_eq!(
        classify_self_report(&spaced),
        SelfReport::Absent,
        "an over-long first line is not a header (fails closed)"
    );
    assert_eq!(
        ask(&spaced),
        TrustVerdict::Reject,
        "prefix-split bypass must reject"
    );

    // A genuine short bare/labeled header on a normal-length first line still classifies as Target.
    assert!(matches!(
        classify_self_report("GPT-5.5 Pro\nReal answer body."),
        SelfReport::Target(_)
    ));

    // r3 #2: non-rendering body chars (combining mark U+0301, bidi isolate U+2066, soft hyphen
    // U+00AD, Arabic letter mark U+061C) must NOT satisfy the body floor — header-only => REJECT.
    assert_eq!(
        ask("GPT-5.5 Pro\n\u{0301}"),
        TrustVerdict::Reject,
        "combining mark is not body"
    );
    assert_eq!(
        ask("GPT-5.5 Pro\n\u{2066}"),
        TrustVerdict::Reject,
        "bidi isolate is not body"
    );
    assert_eq!(
        ask("GPT-5.5 Pro\n\u{00AD}"),
        TrustVerdict::Reject,
        "soft hyphen is not body"
    );
    assert_eq!(
        ask("GPT-5.5 Pro\n\u{061C}"),
        TrustVerdict::Reject,
        "arabic letter mark is not body"
    );

    // But a real decomposed grapheme (base letter + combining mark) HAS a visible base => OK.
    assert_eq!(
        ask("GPT-5.5 Pro\ne\u{0301}"),
        TrustVerdict::Ok,
        "base letter counts as visible body"
    );
}

#[test]
fn ask_params_fail_closed_closes_round4_invisible_body_chars() {
    let ask = |answer: &str| {
        classify_answer_trust_params(
            answer,
            12.0,
            &TrustParams {
                min_hard_s: 0.0,
                min_soft_s: 0.0,
                min_chars: 8,
                require_self_report: true,
                min_body_chars: Some(1),
                legacy_content_checks: true,
            },
        )
        .0
    };
    // r4: blank/filler/unassigned scalars OUTSIDE \p{M} ∪ \p{Cf} must NOT clear the body floor.
    assert_eq!(
        ask("GPT-5.5 Pro\n\u{2800}"),
        TrustVerdict::Reject,
        "braille blank (So) is not body"
    );
    assert_eq!(
        ask("GPT-5.5 Pro\n\u{3164}"),
        TrustVerdict::Reject,
        "hangul filler (Lo/DI) is not body"
    );
    assert_eq!(
        ask("GPT-5.5 Pro\n\u{115F}"),
        TrustVerdict::Reject,
        "hangul choseong filler is not body"
    );
    assert_eq!(
        ask("GPT-5.5 Pro\n\u{1160}"),
        TrustVerdict::Reject,
        "hangul jungseong filler is not body"
    );
    assert_eq!(
        ask("GPT-5.5 Pro\n\u{FFA0}"),
        TrustVerdict::Reject,
        "halfwidth hangul filler is not body"
    );
    assert_eq!(
        ask("GPT-5.5 Pro\n\u{0378}"),
        TrustVerdict::Reject,
        "unassigned scalar (Cn) is not body"
    );
    // r5: U+1D159 MUSICAL SYMBOL NULL NOTEHEAD — category So, NOT default-ignorable, no visual
    // appearance. The one other assigned-blank So scalar (besides U+2800) that needs explicit cover.
    assert_eq!(
        ask("GPT-5.5 Pro\n\u{1D159}"),
        TrustVerdict::Reject,
        "musical null notehead is not body"
    );
    // Real visible glyphs (CJK, emoji base) MUST still count as body => OK (no over-broad drop).
    assert_eq!(
        ask("GPT-5.5 Pro\n中"),
        TrustVerdict::Ok,
        "CJK is visible body"
    );
    assert_eq!(
        ask("GPT-5.5 Pro\n🙂"),
        TrustVerdict::Ok,
        "emoji is visible body"
    );
    // A real musical NOTE (U+1D15E, has a visible notehead) MUST still count — only the NULL
    // notehead is blank, so the explicit set must not over-drop ordinary musical symbols.
    assert_eq!(
        ask("GPT-5.5 Pro\n\u{1D15E}"),
        TrustVerdict::Ok,
        "visible musical symbol is body"
    );
}

#[test]
fn reasoning_duration_parser_cases() {
    assert_eq!(reasoning_duration_seconds("Worked for 27m 40s"), 1660);
    assert_eq!(reasoning_duration_seconds("Worked for 29m"), 1740);
    assert_eq!(reasoning_duration_seconds("Thought for 12s"), 12);
    assert_eq!(reasoning_duration_seconds("Reasoned for 3m"), 180);
    assert_eq!(reasoning_duration_seconds("worked for 1h 2m 3s"), 3723);
    assert_eq!(reasoning_duration_seconds("no reasoning marker at all"), 0);
    assert_eq!(reasoning_duration_seconds("worked for "), 0);
    assert_eq!(reasoning_duration_seconds("thinking about it for fun"), 0);
    assert_eq!(
        reasoning_duration_seconds("Thought for 5s ... Worked for 4m"),
        240
    );
    assert_eq!(reasoning_duration_seconds(""), 0);
}

#[test]
fn disclosure_status_lines_and_carrier_section() {
    let base = DisclosureManifest {
        total_bytes: 10,
        entries: vec![DisclosureEntry {
            role: "attachment".to_string(),
            source: "a|b`c\nd\te".to_string(),
            staged: "01-a.txt".to_string(),
            bytes: 10,
            sha256: "0".repeat(64),
        }],
        overrides: DisclosureOverrides::default(),
        uploaded_artifacts: vec![UploadedArtifact {
            name: "attachments-bundle.zip".to_string(),
            bytes: 99,
            sha256: "1".repeat(64),
        }],
    };
    let text = render_disclosure(&base, "https://chatgpt.com/?temporary-chat=true", true);
    assert!(text.contains("Temporary chat: yes"));
    assert!(text.contains("Secret scan   : PASSED"));
    assert!(text.contains("Source bytes"));
    assert!(text.contains("Carrier bytes"));
    assert!(text.contains("Actually uploaded"));
    assert!(text.contains("attachments-bundle.zip"));
    assert!(text.contains("a\\|bc d e") || text.contains("a\\|bc d"));

    let mut override_manifest = base.clone();
    override_manifest.overrides.allow_secret_like_upload = true;
    let overridden = render_disclosure(
        &override_manifest,
        "https://chatgpt.com/?temporary-chat=true",
        false,
    );
    assert!(overridden.contains("OVERRIDDEN"));
    assert!(!overridden.contains("Secret scan   : PASSED"));

    let mut skip_manifest = base.clone();
    skip_manifest.overrides.skip_secret_scan_for_temporary_chat = true;
    assert!(render_disclosure(
        &skip_manifest,
        "https://chatgpt.com/?temporary-chat=true",
        false
    )
    .contains("SKIPPED"));
    assert!(render_disclosure(
        &skip_manifest,
        "https://chatgpt.com/c/abc?x=temporary-chat=true",
        false
    )
    .contains("INVALID CONFIG"));
}

#[test]
fn download_manifest_parse_verify_and_url_guards() {
    let sha_a = "a".repeat(64);
    let sha_b = "B".repeat(64);
    let reply = format!(
        "before\n```text\nDOWNLOAD-MANIFEST\n{sha_a}  artifact.zip\nmalformed\n{sha_b}  nested/report.md\n{}  ../bad.txt\nEND-DOWNLOAD-MANIFEST\n```\nafter",
        "c".repeat(64)
    );
    let entries = parse_download_manifest(&reply);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].sha256, sha_a);
    assert_eq!(entries[0].name, "artifact.zip");
    assert_eq!(entries[1].sha256, sha_b.to_ascii_lowercase());
    assert_eq!(entries[1].path, "nested/report.md");

    assert_eq!(
        classify_download_verification(Some(&sha_a), Some(&sha_a)),
        DownloadVerification::Keep
    );
    assert_eq!(
        classify_download_verification(Some(&sha_a), Some(&sha_b)),
        DownloadVerification::Mismatch
    );
    assert_eq!(
        classify_download_verification(Some(&sha_a), None),
        DownloadVerification::Missing
    );
    assert_eq!(
        safe_download_basename("`dir/report.md`"),
        Some("report.md".to_string())
    );
    assert_eq!(safe_download_basename("../bad"), Some("bad".to_string()));

    let by_name = manifest_entry_by_name(&[
        DownloadManifestEntry {
            sha256: sha_a.clone(),
            path: "old/report.md".to_string(),
            name: "report.md".to_string(),
        },
        DownloadManifestEntry {
            sha256: sha_b.to_ascii_lowercase(),
            path: "new/report.md".to_string(),
            name: "report.md".to_string(),
        },
    ]);
    assert_eq!(by_name.get("report.md").unwrap().path, "new/report.md");

    let interp = "https://chatgpt.com/backend-api/conversation/C/interpreter/download?message_id=M&sandbox_path=/mnt/data/v.md";
    assert!(is_chatgpt_interpreter_download_url(interp));
    assert_eq!(chatgpt_interpreter_download_reject_reason(interp), None);
    assert!(!is_chatgpt_interpreter_download_url(
        "https://evil.example.com/interpreter/download?sandbox_path=/mnt/data/pwn.md"
    ));
    assert!(!is_chatgpt_interpreter_download_url(
        "https://chatgpt.com.evil.com/backend-api/conversation/C/interpreter/download"
    ));
    assert!(!is_chatgpt_interpreter_download_url("https://chatgpt.com/backend-api/conversation/C/interpreter/download?message_id=M&sandbox_path=/mnt/data/../pwn.md"));
    assert!(is_chatgpt_estuary_content_url(
        "https://chatgpt.com/backend-api/estuary/content?id=F"
    ));
    assert!(!is_chatgpt_estuary_content_url(
        "https://evil.example.com/backend-api/estuary/content?id=F"
    ));
    assert!(is_sandbox_mnt_data_href(
        "sandbox:/mnt/data/implemented-output.zip"
    ));
    assert!(!is_sandbox_mnt_data_href("sandbox:/mnt/data/../secret.txt"));
    assert!(is_files_oaiusercontent_download_url(
        "https://files.oaiusercontent.com/file-abc?sig=1"
    ));
    assert!(!is_files_oaiusercontent_download_url(
        "https://files.oaiusercontent.com.evil.example/file-abc"
    ));
    assert!(!is_files_oaiusercontent_download_url(
        "http://files.oaiusercontent.com/file-abc"
    ));
    assert!(!is_files_oaiusercontent_download_url(
        "https://files.oaiusercontent.com/a/%2e%2e/b"
    ));
}

#[test]
fn path_jail_rejects_traversal_outside_and_symlink_escape() {
    let dir = temp_dir("jail");
    let root = dir.join("root");
    let outside = dir.join("outside");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&outside).unwrap();
    let inside_file = root.join("ok.txt");
    fs::write(&inside_file, "ok").unwrap();
    let outside_file = outside.join("secret.txt");
    fs::write(&outside_file, "secret").unwrap();

    let resolved = path_within_roots(&inside_file, std::slice::from_ref(&root)).unwrap();
    assert!(resolved.ends_with(Path::new("ok.txt")));
    assert!(path_within_roots(
        &root.join("../outside/secret.txt"),
        std::slice::from_ref(&root)
    )
    .is_err());
    assert!(path_within_roots(&outside_file, std::slice::from_ref(&root)).is_err());

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let link = root.join("link.txt");
        symlink(&outside_file, &link).unwrap();
        assert!(path_within_roots(&link, &[root]).is_err());
    }
}

#[test]
fn cookie_tiers_match_protected_and_deletable_sets() {
    for name in [
        "__Secure-next-auth.session-token.0",
        "__Secure-next-auth.session-token.1",
        "__Secure-oai-is",
        "oai-client-auth-info",
        "__Host-next-auth.csrf-token",
        "cf_clearance",
        "_puid",
        "oai-sc",
    ] {
        assert!(cookie_protected(name), "{name} should be protected");
        assert!(!cookie_deletable(name), "{name} should not be deletable");
        assert_eq!(cookie_delete_tier(name), 0);
    }
    for name in [
        "conv_key_abc",
        "conv_key_6a211573-bdc0-83ea-9678-6beaa8ed48c9",
    ] {
        assert!(!cookie_protected(name));
        assert!(cookie_deletable(name));
        assert_eq!(cookie_delete_tier(name), 1);
    }
    for name in [
        "_ga",
        "_dd_s",
        "g_state",
        "oai-sidebar-sections",
        "oai-last-model-config",
    ] {
        assert!(!cookie_protected(name));
        assert!(cookie_deletable(name));
        assert_eq!(cookie_delete_tier(name), 2);
    }
    for name in ["__cf_bm", "_cfuvid"] {
        assert!(!cookie_protected(name));
        assert!(cookie_deletable(name));
        assert_eq!(cookie_delete_tier(name), 3);
    }
    assert!(!cookie_deletable("some-random-cookie"));
    assert_eq!(cookie_delete_tier("some-random-cookie"), 0);
}

mod streaming {
    use super::*;
    use gate::secret::{StreamOutcome, StreamScanConfig, StreamingSecretScanner};
    use gate::upload::UploadReason;

    const TINY_OVERLAP: usize = 16 * 1024;
    const TINY_CHUNK: usize = 512;
    const TINY_MAX_RUN: usize = 2 * 1024;

    fn tiny_config(retain_all_hits: bool) -> StreamScanConfig {
        StreamScanConfig {
            overlap: TINY_OVERLAP,
            chunk: TINY_CHUNK,
            max_run: TINY_MAX_RUN,
            scan_content: true,
            retain_all_hits,
        }
    }

    fn streaming_hits_for_chunks(input: &str, chunks: &[usize]) -> Vec<gate::SecretHit> {
        let mut scanner = StreamingSecretScanner::new(tiny_config(true));
        let bytes = input.as_bytes();
        let mut pos = 0_usize;
        for chunk in chunks {
            let end = pos.saturating_add(*chunk).min(bytes.len());
            scanner.update(&bytes[pos..end]).unwrap();
            pos = end;
        }
        if pos < bytes.len() {
            scanner.update(&bytes[pos..]).unwrap();
        }
        match scanner.finish().outcome {
            StreamOutcome::Clean => Vec::new(),
            StreamOutcome::Hits(hits) => hits,
            StreamOutcome::Overflow => panic!("unexpected streaming overflow"),
        }
    }

    fn assert_parity(input: &str, chunks: &[usize]) {
        let expected = scan_text_for_secrets(input);
        let actual = streaming_hits_for_chunks(input, chunks);
        assert_eq!(
            actual,
            expected,
            "streaming/whole-buffer mismatch for len={} chunks={chunks:?}",
            input.len()
        );
    }

    fn finish_for_bytes(bytes: &[u8], cfg: StreamScanConfig) -> gate::StreamScanResult {
        let mut scanner = StreamingSecretScanner::new(cfg);
        for chunk in bytes.chunks(TINY_CHUNK) {
            scanner.update(chunk).unwrap();
        }
        scanner.finish()
    }

    fn small_cfg() -> StreamScanConfig {
        // max_run >= DETECTOR_SPAN_BOUND (256) is now a construction invariant
        // (bound-by-design, D31); overlap > 256 + 6*max_run + 2*chunk.
        StreamScanConfig {
            overlap: 4096,
            chunk: 128,
            max_run: 256,
            scan_content: true,
            retain_all_hits: true,
        }
    }

    // Feed bytes tolerating the overflow signal: update() returns Err(()) once a
    // run overflows, which is the expected path for these tests.
    fn outcome_tolerating_overflow(text: &str, cfg: StreamScanConfig) -> StreamOutcome {
        let chunk = cfg.chunk;
        let mut scanner = StreamingSecretScanner::new(cfg);
        for piece in text.as_bytes().chunks(chunk) {
            let _ = scanner.update(piece);
        }
        scanner.finish().outcome
    }

    // S2 bound-by-design (D31): an over-long NON-value separator / name / scheme span
    // is bounded out of the DETECTOR, so the whole-buffer scanner no longer matches
    // these pathological forms — and the streaming scanner agrees (both Clean). This
    // is the structural class-closure that replaces the round-1..3 name/whitespace/
    // scheme overflow sentinels (which only fail-closed and never closed the class).
    // Covers the former findings 3 name-suffix, 3A whitespace, 3C prefix, and round-3
    // 3D-1 (quoted hyphen prefix), 3D-2 (scheme tail), 3D-3 (auth object whitespace).
    #[test]
    fn bound_by_design_overlong_glue_spans_are_clean_in_both_scanners() {
        let n = small_cfg().overlap + 256; // far exceeds DETECTOR_SPAN_BOUND (256)
        let cases = [
            // name suffix after the keyword (unquoted + quoted)
            format!("api_key{} = \"abcdefghijklmnop\"", "A".repeat(n)),
            format!("\"api_key{}\": \"abcdefghijkl\"", "A".repeat(n)),
            // assignment separator whitespace, before and after the operator
            format!("\"api_key\"{}= \"abcdefghijkl\"", " ".repeat(n)),
            format!("api_key ={} \"abcdefghijklmnop\"", " ".repeat(n)),
            // quoted pre-keyword hyphen prefix: the opening quote is the required
            // left anchor BEFORE the huge run, so the run breaks the quote->keyword
            // span. (The UNQUOTED prefix has no left anchor, so the detector simply
            // anchors on the keyword and uses the last <=256 prefix chars -> it's a
            // normal Hit in both scanners, parity-preserved, not Clean.)
            format!("\"{}secret\"=\"abcdefghijkl\"", "-".repeat(n)),
            // connection scheme tail
            format!("a{}://u:p@", "1".repeat(n)),
            // auth object-form separator whitespace
            format!(
                "name{}=authorization value=basic AAAAAAAAAAAAAAAA",
                " ".repeat(n)
            ),
        ];
        for text in &cases {
            let head = &text[..text.len().min(40)];
            assert!(
                scan_text_for_secrets(text).is_empty(),
                "bounded detector must NOT match an over-long glue span: {head:?}"
            );
            assert_eq!(
                outcome_tolerating_overflow(text, small_cfg()),
                StreamOutcome::Clean,
                "streaming must agree (Clean) for over-long glue span: {head:?}"
            );
        }
    }

    // Value runs are NOT bounded by design (a secret can legitimately be long) and
    // still overflow fail-closed, with their detector anchor staying in-window.
    // Former findings 3B (connection user) and 3D-4 (reverse auth value).
    #[test]
    fn connection_string_user_value_run_overflows() {
        let text = format!("postgresql://{}:p@", "u".repeat(small_cfg().overlap + 256));
        assert!(
            !scan_text_for_secrets(&text).is_empty(),
            "whole-buffer detector must see the connection string"
        );
        assert_eq!(
            outcome_tolerating_overflow(&text, small_cfg()),
            StreamOutcome::Overflow
        );
    }

    #[test]
    fn reverse_auth_value_run_overflows() {
        let text = format!(
            "value=basic {} name=authorization",
            "A".repeat(small_cfg().overlap + 256)
        );
        assert!(
            !scan_text_for_secrets(&text).is_empty(),
            "whole-buffer detector must see the reverse auth header"
        );
        assert_eq!(
            outcome_tolerating_overflow(&text, small_cfg()),
            StreamOutcome::Overflow
        );
    }

    // Round-5 blocker fix (D32): the auth object/reverse `[\s\S]{0,80}` gap is bounded
    // in Unicode SCALARS (80*4 = 320 bytes), so MATCH_CONTEXT_SLACK was raised 256->512
    // to keep the richest reverse-auth match inside 6*max_run+slack. This is the
    // reviewer's concrete failing input: pre-fix the ~1913-byte match exceeded the old
    // 1792-byte lookback and streamed Clean (fail-open); post-fix it is detected (the
    // value is < max_run, so it is a Hit, not an overflow).
    #[test]
    fn reverse_auth_with_multibyte_gap_is_detected_not_fail_open() {
        let ws = " ".repeat(256);
        let scheme = format!("A{}", "a".repeat(30)); // 31-byte custom scheme
        let sep = " ".repeat(256);
        let tok = format!("{}1", "a".repeat(254)); // 255 bytes, contains a digit
        let gap = "\u{1F600}".repeat(80); // 80 scalars = 320 bytes
        let text = format!("value{ws}:{ws}\"{scheme}{sep}{tok}\"{gap}name{ws}:{ws}\"authorization");
        assert!(
            !scan_text_for_secrets(&text).is_empty(),
            "whole-buffer detector must see the reverse auth header"
        );
        let cfg = StreamScanConfig {
            overlap: 4096,
            chunk: 64,
            max_run: 256,
            scan_content: true,
            retain_all_hits: true,
        };
        assert!(
            !matches!(
                outcome_tolerating_overflow(&text, cfg),
                StreamOutcome::Clean
            ),
            "streaming must NOT fail open (Clean) on a reverse-auth match with a multibyte gap"
        );
    }

    fn valid_utf8_samples() -> Vec<String> {
        let slack_app = frag(&["xapp", "-1-", "A0000-111-", "abcdefghij"]);
        let redaction_case = frag(&[
            "github_",
            "pat_",
            &"A".repeat(30),
            " and Authorization: Basic ",
            &b64(b"adm:pw"),
            " here",
        ]);
        let padded_slack = frag(&[
            &"a".repeat(TINY_OVERLAP + 37),
            "\n",
            &slack_app,
            "\n",
            &"z".repeat(TINY_OVERLAP + 11),
        ]);
        let padded_unquoted = frag(&[
            &"benign\n".repeat((TINY_OVERLAP / 7) + 3),
            "API_TOKEN=",
            &"A".repeat(24),
            "\n",
        ]);

        vec![
            frag(&["-----BEGIN ", "OPENSSH PRIVATE KEY-----"]),
            frag(&["sk-proj-", &"A".repeat(24)]),
            frag(&["sk-", &"B".repeat(24)]),
            frag(&["rk_live_", &"C".repeat(20)]),
            frag(&["AKIA", "1234567890ABCDEF"]),
            frag(&["github_", "pat_", &"D".repeat(30)]),
            frag(&["ghp_", &"E".repeat(30)]),
            frag(&["glpat-", &"F".repeat(20)]),
            frag(&["npm_", &"G".repeat(32)]),
            frag(&["xoxb-", &"H".repeat(20)]),
            slack_app,
            frag(&["AIza", &"I".repeat(35)]),
            frag(&["ya29.", &"J".repeat(20)]),
            frag(&["eyJ", "abcdefgh", ".", "ijklmnop", ".", "sigABC1"]),
            frag(&["Authorization: ", "Bearer ", &"K".repeat(24)]),
            frag(&["postgres", "://user:", "passw0rdvalue", "@db/prod"]),
            frag(&["'", "api_key", "': '", &"L".repeat(16), "'"]),
            frag(&["API_TOKEN=", &"M".repeat(24)]),
            frag(&["Authorization: ", "Token ", &"N".repeat(24)]),
            frag(&[
                "value: \"",
                "Token ",
                &"O".repeat(24),
                "\", name: \"Authorization\"",
            ]),
            frag(&["Authorization: Basic ", &b64(b"u:p")]),
            redaction_case,
            padded_slack,
            padded_unquoted,
        ]
    }

    #[test]
    fn exhaustive_split_parity_for_valid_utf8_samples() {
        let slack_app = frag(&["xapp", "-1-", "A0000-111-", "abcdefghij"]);
        assert_eq!(slack_app.len(), 27);
        assert_parity(&slack_app, &[17, 10]);

        for sample in valid_utf8_samples() {
            let len = sample.len();
            // Exhaustive every-split parity for SMALL samples (where boundary bugs hide).
            // For the large padded samples (~TINY_OVERLAP-sized) every split is O(len^2) and
            // far too slow for the gate, so cover the boundary-sensitive split points (start,
            // end, the overlap/eviction boundary, midpoint) plus a stride across the body.
            if len <= 1024 {
                for k in 0..=len {
                    assert_parity(&sample, &[k, len - k]);
                }
            } else {
                let mut two_way: std::collections::BTreeSet<usize> =
                    std::collections::BTreeSet::new();
                for k in 0..=10.min(len) {
                    two_way.insert(k);
                    two_way.insert(len - k);
                }
                for off in 0..=2 {
                    two_way.insert(TINY_OVERLAP.saturating_sub(off));
                    two_way.insert((TINY_OVERLAP + off).min(len));
                }
                two_way.insert(len / 2);
                let stride = (len / 120).max(1);
                let mut k = 0;
                while k <= len {
                    two_way.insert(k);
                    k += stride;
                }
                for &k in &two_way {
                    assert_parity(&sample, &[k, len - k]);
                }
            }

            let mut points = vec![
                0,
                1,
                len / 4,
                len / 2,
                (len * 3) / 4,
                len.saturating_sub(1),
                len,
            ];
            points.sort_unstable();
            points.dedup();
            for &a in &points {
                for &b in points.iter().filter(|&&b| b >= a) {
                    assert_parity(&sample, &[a, b - a, len - b]);
                }
            }
        }
    }

    #[test]
    fn chunk_size_sweep_preserves_parity() {
        let sample = frag(&[
            "πrefix ",
            &"benign-".repeat(300),
            " xapp-1-A0000-111-abcdefghij ",
            "中 ",
            "Authorization: Basic ",
            &b64(b"u:p"),
            " suffix",
        ]);
        let len = sample.len();
        for size in [1, 2, 3, 5, 7, 13, len.saturating_sub(1), len] {
            let size = size.max(1);
            let mut chunks = Vec::new();
            let mut remaining = len;
            while remaining > 0 {
                let n = remaining.min(size);
                chunks.push(n);
                remaining -= n;
            }
            assert_parity(&sample, &chunks);
        }

        let mut seed = 0x5eed_cafe_u64;
        let mut chunks = Vec::new();
        let mut remaining = len;
        while remaining > 0 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let n = remaining.min(((seed >> 33) as usize % 97) + 1);
            chunks.push(n);
            remaining -= n;
        }
        assert_parity(&sample, &chunks);
    }

    #[test]
    fn armed_sentinels_fail_closed_without_large_regex_repetitions() {
        let over = TINY_MAX_RUN + 1;
        let under = TINY_MAX_RUN - 1;
        // Over-long VALUE runs overflow (fail-closed) — value sentinels are kept.
        let overflow_cases = [
            format!("\"api_key\" = \"{}\"", ";".repeat(over)),
            format!("postgres://user:{}@host/db", ";".repeat(over)),
            format!("Authorization: Basic {}", "A".repeat(over)),
        ];
        for case in &overflow_cases {
            let mut scanner = StreamingSecretScanner::new(tiny_config(true));
            assert!(
                scanner.update(case.as_bytes()).is_err(),
                "value case did not overflow"
            );
            assert!(matches!(scanner.finish().outcome, StreamOutcome::Overflow));
        }
        // Over-long SEPARATOR runs are bounded-by-design out of the detector (D31):
        // the scheme separator is `[\\ \t\r\n\x0C]{1,256}`, so a 2049-char separator
        // is detector-Clean in BOTH scanners (no sentinel, no overflow) — the
        // structural class-closure that replaces the old armed separator sentinel.
        let bounded_clean_cases = [
            format!(
                "Authorization: token{}{}",
                "\\".repeat(over),
                "A1".repeat(12)
            ),
            format!(
                "Authorization: token{}{}",
                " ".repeat(over),
                "A1".repeat(12)
            ),
        ];
        for case in &bounded_clean_cases {
            assert!(
                scan_text_for_secrets(case).is_empty(),
                "bounded separator must be detector-Clean"
            );
            assert_eq!(
                outcome_tolerating_overflow(case, tiny_config(true)),
                StreamOutcome::Clean
            );
        }

        let under_cases = [
            format!("\"api_key\" = \"{}\"", ";".repeat(under)),
            format!("postgres://user:{}@host/db", ";".repeat(under)),
            format!(
                "Authorization: token{}{}",
                "\\".repeat(under),
                "A1".repeat(12)
            ),
            format!("Authorization: Basic {}", "A".repeat(under)),
            format!(
                "Authorization: token{}{}",
                " ".repeat(under),
                "A1".repeat(12)
            ),
        ];
        for case in &under_cases {
            assert_parity(case, &[TINY_CHUNK, case.len().saturating_sub(TINY_CHUNK)]);
        }
    }

    #[test]
    fn benign_long_runs_do_not_overtrip() {
        let benign = "a".repeat(TINY_MAX_RUN * 4);
        assert!(matches!(
            finish_for_bytes(benign.as_bytes(), tiny_config(true)).outcome,
            StreamOutcome::Clean
        ));

        let large = vec![b'a'; (MAX_UPLOAD_FILE_BYTES + 1) as usize];
        assert!(matches!(
            finish_for_bytes(&large, tiny_config(true)).outcome,
            StreamOutcome::Clean
        ));

        let dir = temp_dir("streaming_large_benign");
        let path = dir.join("large_blob.txt");
        fs::write(&path, large).unwrap();
        assert!(validate_upload_source(&path, true, false, false).is_ok());
    }

    #[test]
    fn bounded_dirty_path_retains_representatives_only() {
        let mut scanner = StreamingSecretScanner::new(StreamScanConfig {
            retain_all_hits: false,
            ..tiny_config(true)
        });
        for _ in 0..(TINY_OVERLAP / TINY_CHUNK + 20) {
            scanner
                .update(b"ordinary text without credentials\n")
                .unwrap();
        }
        scanner
            .update(frag(&["github_", "pat_", &"A".repeat(30)]).as_bytes())
            .unwrap();
        match scanner.finish().outcome {
            StreamOutcome::Hits(hits) => {
                assert_eq!(hits.len(), 1);
                assert_eq!(hits[0].pattern, "github_pat");
            }
            other => panic!("expected one retained representative hit, got {other:?}"),
        }

        let repeated = frag(&["AKIA", "1234567890ABCDEF", " "]).repeat(2000);
        let result = finish_for_bytes(
            repeated.as_bytes(),
            StreamScanConfig {
                retain_all_hits: false,
                ..tiny_config(true)
            },
        );
        match result.outcome {
            StreamOutcome::Hits(hits) => {
                assert_eq!(hits.len(), 1);
                assert_eq!(hits[0].pattern, "aws_access_key_id");
            }
            other => panic!("expected bounded dirty hits, got {other:?}"),
        }
    }

    #[test]
    fn upload_driver_allows_secret_shapes_and_keeps_binary_checks() {
        let dir = temp_dir("streaming_driver");

        let nul_secret = dir.join("nul_blob.txt");
        fs::write(
            &nul_secret,
            frag(&["prefix\0\nAPI_TOKEN=", &"A".repeat(24), "\n"]).as_bytes(),
        )
        .unwrap();
        validate_upload_source_ext(&nul_secret, false, true, false, false).unwrap();

        let large_secret = dir.join("large_blob.txt");
        let mut data = vec![b'a'; (MAX_UPLOAD_FILE_BYTES + 1) as usize];
        data[0] = 0;
        data.extend_from_slice(frag(&["\nAPI_TOKEN=", &"B".repeat(24), "\n"]).as_bytes());
        fs::write(&large_secret, data).unwrap();
        validate_upload_source_ext(&large_secret, true, true, false, false).unwrap();

        let skip_binary = dir.join("skip_blob.bin");
        fs::write(&skip_binary, b"plain\0binary\n").unwrap();
        let err = validate_upload_source_ext(&skip_binary, false, false, false, true).unwrap_err();
        assert_eq!(err.reason, UploadReason::Binary);
    }

    #[test]
    fn streaming_hash_matches_sha256_file_for_fixtures() {
        let dir = temp_dir("streaming_hash");
        let fixtures: Vec<(&str, Vec<u8>)> = vec![
            ("plain.txt", b"hello\n".to_vec()),
            (
                "content_blob.txt",
                frag(&["π ", "Authorization: Basic ", &b64(b"u:p"), "\n"]).into_bytes(),
            ),
            ("nul_blob.bin", b"abc\0def".to_vec()),
            ("non_utf8.bin", vec![0xff, b'A', b'P', b'I', b'_']),
        ];

        for (name, bytes) in fixtures {
            let path = dir.join(name);
            fs::write(&path, &bytes).unwrap();
            let result = finish_for_bytes(&bytes, tiny_config(true));
            assert_eq!(
                result.sha256_hex,
                sha256_file(&path).unwrap(),
                "fixture={name}"
            );
        }
    }
}

#[test]
fn unique_upload_names_are_case_insensitive() {
    let mut used = HashSet::new();
    let a = gate::unique_upload_name(Path::new("Report.TXT"), 1, &mut used);
    let b = gate::unique_upload_name(Path::new("report.txt"), 1, &mut used);
    assert_eq!(a, "01-Report.TXT");
    assert_eq!(b, "01-report-2.txt");
}

// ---------------------------------------------------------------------------
// Phase 4 — gate archive packer/verifier forged-input rejection.
// A gate-BUILT archive must round-trip through verify_archive_upload; a forged or hand-crafted zip
// the packer would never produce must be REJECTED (member-collision, non-regular entries, a forged
// manifest entry). These hand-build raw zips with the `zip` writer to bypass the gate packer.
// ---------------------------------------------------------------------------

fn stored_opts() -> SimpleFileOptions {
    // Phase 4 round-7: pin the gate-canonical fixed DOS timestamp so these hand-forged archives pass
    // the layout-normalization timestamp/attr checks and the tests isolate the behavior they intend
    // (symlink / collision / etc.), not the canonicalization short-circuit.
    SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .unix_permissions(0o600)
        .last_modified_time(zip::DateTime::default())
}

fn sha256_bytes(bytes: &[u8]) -> String {
    let p = temp_dir("sha").join("blob");
    fs::write(&p, bytes).unwrap();
    sha256_file(&p).unwrap()
}

fn forged_manifest_json(entries: &[(&str, u64, &str)]) -> String {
    let v: Vec<ManifestEntry> = entries
        .iter()
        .map(|(p, s, h)| ManifestEntry {
            path: (*p).to_string(),
            size: *s,
            sha256: (*h).to_string(),
        })
        .collect();
    serde_json::to_string(&v).unwrap()
}

#[test]
fn gate_packed_archive_round_trips_through_verify() {
    // Regression guard for the Phase 4 verifier edits: a normally packed archive still verifies.
    let root = temp_dir("pack_root");
    fs::write(root.join("a.txt"), b"hello world\n").unwrap();
    fs::write(root.join("b.txt"), b"second member\n").unwrap();
    let out = temp_dir("pack_out").join("bundle.zip");
    let res = pack_archive(PackRequest {
        root: root.clone(),
        members: vec!["a.txt".to_string(), "b.txt".to_string()],
        out_path: out.clone(),
    })
    .expect("gate pack should succeed on clean members");
    assert_eq!(res.member_count, 2);
    let verified = verify_archive_upload(&out).expect("gate-built archive must pass verify");
    assert_eq!(verified.member_count, 2);
}

#[test]
fn pack_rejects_members_aliasing_the_manifest_name() {
    // Bug A: the packer must reserve the manifest's canonical key so a case-fold/Unicode alias of the
    // reserved manifest name cannot be smuggled in as a user member (it would collide with the real
    // manifest on a case-insensitive extractor). The exact name keeps the dedicated reserved error.
    let root = temp_dir("alias_root");

    let exact = pack_archive(PackRequest {
        root: root.clone(),
        members: vec![MANIFEST_NAME.to_string()],
        out_path: temp_dir("alias_out1").join("x.zip"),
    });
    assert!(matches!(
        exact
            .expect_err("exact manifest name must be rejected")
            .reason,
        PackFailureReason::ReservedManifestName
    ));

    // Case-fold alias -> caught by the seeded collision set (bug A fix). Without the seed this member
    // passes name validation and the packer would then write it alongside the real manifest.
    let aliased = pack_archive(PackRequest {
        root: root.clone(),
        members: vec![MANIFEST_NAME.to_uppercase()],
        out_path: temp_dir("alias_out2").join("x.zip"),
    });
    let reason = aliased
        .expect_err("manifest-aliasing member must be rejected")
        .reason;
    assert!(
        matches!(
            reason,
            PackFailureReason::CaseFoldCollision
                | PackFailureReason::UnicodeCollision
                | PackFailureReason::ReservedManifestName
        ),
        "unexpected reason: {reason:?}"
    );

    // NFKC compatibility alias (Phase 4 round-2): U+017F LONG S folds to 's' under NFKC, so a member
    // with `ſ` substituted for `s` canonicalizes to the reserved manifest name and must be rejected.
    // Under the prior NFC + to_lowercase key this slipped through — this locks the NFKC upgrade.
    let longs = MANIFEST_NAME.replace('s', "\u{017F}");
    assert_ne!(longs, MANIFEST_NAME);
    let nfkc_reason = pack_archive(PackRequest {
        root: root.clone(),
        members: vec![longs],
        out_path: temp_dir("alias_out3").join("x.zip"),
    })
    .expect_err("NFKC-folding manifest alias must be rejected")
    .reason;
    assert!(
        matches!(
            nfkc_reason,
            PackFailureReason::CaseFoldCollision | PackFailureReason::UnicodeCollision
        ),
        "unexpected reason: {nfkc_reason:?}"
    );
}

#[test]
fn verify_rejects_case_fold_member_collision() {
    // Bug C: the verifier must run the same cross-member canonical collision check as the packer. Two
    // members differing only by case both pass per-name validation but collide on extraction.
    let out = temp_dir("collide_out").join("forged.zip");
    {
        let file = fs::File::create(&out).unwrap();
        let mut zw = ZipWriter::new(file);
        let opts = stored_opts();
        // Give the first member a VALID manifest hash so its iteration completes and the colliding
        // second member reaches the collision check (the per-member sha256 cross-check runs later in
        // the same iteration, so a bogus hash on the first member would short-circuit with VerifyFailed
        // before the collision is ever detected).
        let body = b"dup";
        let h = sha256_bytes(body);
        zw.start_file("File.txt", opts).unwrap();
        zw.write_all(body).unwrap();
        zw.start_file("file.txt", opts).unwrap();
        zw.write_all(body).unwrap();
        zw.start_file(MANIFEST_NAME, opts).unwrap();
        zw.write_all(forged_manifest_json(&[("File.txt", 3, &h), ("file.txt", 3, &h)]).as_bytes())
            .unwrap();
        zw.finish().unwrap();
    }
    let reason = verify_archive_upload(&out)
        .expect_err("case-fold-colliding members must be rejected")
        .reason;
    assert!(
        matches!(
            reason,
            PackFailureReason::CaseFoldCollision | PackFailureReason::UnicodeCollision
        ),
        "unexpected reason: {reason:?}"
    );
}

#[test]
fn verify_rejects_symlink_member() {
    // Bug E: a non-regular member (symlink here; FIFO/char/block/socket share the code path) must be
    // rejected — it would resolve out-of-tree on extraction. The symlink is the only user member so
    // the type check fires before any manifest cross-check.
    let out = temp_dir("symmember_out").join("forged.zip");
    {
        let file = fs::File::create(&out).unwrap();
        let mut zw = ZipWriter::new(file);
        let opts = stored_opts();
        zw.add_symlink("b.txt", "/etc/passwd", opts).unwrap();
        zw.start_file(MANIFEST_NAME, opts).unwrap();
        zw.write_all(forged_manifest_json(&[("b.txt", 0, "00")]).as_bytes())
            .unwrap();
        zw.finish().unwrap();
    }
    let reason = verify_archive_upload(&out)
        .expect_err("symlink member must be rejected")
        .reason;
    assert_eq!(reason, PackFailureReason::NotRegularFile);
}

#[test]
fn verify_rejects_symlink_manifest_entry() {
    // Bug D (primary): the manifest entry itself must be type-checked before it is read. A forged
    // archive that stores the gate manifest as a symlink previously slipped through the member loop's
    // manifest `continue` and was read as bytes by read_manifest_from_archive with no type check.
    let out = temp_dir("symmanifest_out").join("forged.zip");
    {
        let file = fs::File::create(&out).unwrap();
        let mut zw = ZipWriter::new(file);
        let opts = stored_opts();
        zw.start_file("a.txt", opts).unwrap();
        zw.write_all(b"hi").unwrap();
        zw.add_symlink(MANIFEST_NAME, "/evil/target", opts).unwrap();
        zw.finish().unwrap();
    }
    let reason = verify_archive_upload(&out)
        .expect_err("symlink manifest entry must be rejected")
        .reason;
    assert_eq!(reason, PackFailureReason::NotRegularFile);
}

#[test]
fn scanner_does_not_flag_csrf_or_session_config_names() {
    // Phase 4 round-2: bare `csrf` and `session[_-]?(token|id)` were REVERTED from SECRET_KEY_WORDS —
    // they false-positive on benign config NAMES under the substring detector (no identifier boundary).
    // Lock that these stay CLEAN. (Real `*_token` secrets stay covered by the existing `token` keyword,
    // exercised separately by secret_scanner_provider_and_key_value_cases.) Inputs are assembled from
    // frag() pieces (the keyword substring is split out as its own fragment) so this SOURCE file holds
    // no contiguous keyword+value secret shape — the runtime string is the full config line, but the
    // file stays uploadable through the gate's own upload scanner. Values are deliberately innocuous
    // (>=12 chars so the detector WOULD fire if the key keyword were still present).
    let csrf = "csrf";
    let session = "session";
    let benigns = [
        frag(&["{\"", csrf, "HeaderName\": \"header-name-marker-value\"}"]),
        frag(&["{\"", csrf, "FieldName\": \"field-name-marker-value\"}"]),
        frag(&["{\"", csrf, "CookieName\": \"cookie-name-marker-value\"}"]),
        frag(&["{\"pos", session, "Id\": \"identifier-marker-value\"}"]),
        frag(&["{\"ob", session, "Id\": \"identifier-marker-value\"}"]),
    ];
    for benign in &benigns {
        assert!(
            scan_text_for_secrets(benign).is_empty(),
            "benign config name must not be flagged after the csrf/session revert: {benign}"
        );
    }
}

#[test]
fn verify_rejects_manifest_with_unknown_field() {
    // Phase 4 round-3 (B1): a forged manifest with an extra/ignored JSON field must be rejected
    // (#[serde(deny_unknown_fields)]) — otherwise it could carry scanner-detectable plaintext in a
    // field the verifier never content-scans, while member-set/hash checks still pass.
    let out = temp_dir("unknownfield_out").join("forged.zip");
    {
        let file = fs::File::create(&out).unwrap();
        let mut zw = ZipWriter::new(file);
        let opts = stored_opts();
        zw.start_file("a.txt", opts).unwrap();
        zw.write_all(b"hi").unwrap();
        // Manifest carrying a field beyond path/size/sha256 (the value here is innocuous; the point is
        // the unknown KEY must be refused regardless of value). The member hash below is the REAL hash of
        // "hi" so the only failure mode is the unknown field (not a hash mismatch) — isolating the schema
        // rejection precisely (Phase 4 round-4 nit).
        let h = sha256_bytes(b"hi");
        let manifest = frag(&[
            "[{\"path\":\"a.txt\",\"size\":2,\"sha256\":\"",
            &h,
            "\",\"ignored\":\"extra-carrier-field\"}]",
        ]);
        zw.start_file(MANIFEST_NAME, opts).unwrap();
        zw.write_all(manifest.as_bytes()).unwrap();
        zw.finish().unwrap();
    }
    let reason = verify_archive_upload(&out)
        .expect_err("manifest with an unknown field must be rejected")
        .reason;
    assert_eq!(reason, PackFailureReason::VerifyFailed);
}

#[test]
fn verify_rejects_archive_with_zip_comment() {
    // Phase 4 round-3: a ZIP archive comment is a metadata carrier the gate packer never writes; reject
    // it (it can carry plaintext outside any scanned member body). The archive is otherwise valid (real
    // hash) so the rejection isolates the comment check.
    let out = temp_dir("zipcomment_out").join("forged.zip");
    {
        let file = fs::File::create(&out).unwrap();
        let mut zw = ZipWriter::new(file);
        let opts = stored_opts();
        let body = b"hi";
        let h = sha256_bytes(body);
        zw.start_file("a.txt", opts).unwrap();
        zw.write_all(body).unwrap();
        zw.start_file(MANIFEST_NAME, opts).unwrap();
        zw.write_all(forged_manifest_json(&[("a.txt", 2, &h)]).as_bytes())
            .unwrap();
        zw.set_comment("benign-looking archive comment");
        zw.finish().unwrap();
    }
    let reason = verify_archive_upload(&out)
        .expect_err("archive with a ZIP comment must be rejected")
        .reason;
    assert_eq!(reason, PackFailureReason::VerifyFailed);
}

// ---- Phase 4 round-4: raw-ZIP-layout invariant forged-input rejection ----

// Build a clean gate-style ZIP in a buffer; returns the bytes plus the byte offset where each member's
// data begins. We hand-emit local + central records in the gate's deterministic layout so we can then
// surgically mutate one carrier byte (preamble / local filename / local extra) to prove rejection.
fn clean_gate_style_zip(member_name: &str, member_body: &[u8]) -> Vec<u8> {
    // The simplest correct construction: delegate to the gate packer via a temp root, then read back.
    let root = temp_dir("cleanzip");
    let path = root.join(member_name);
    fs::write(&path, member_body).unwrap();
    let out = temp_dir("cleanzip_out").join("clean.zip");
    pack_archive(PackRequest {
        root: root.clone(),
        members: vec![member_name.to_string()],
        out_path: out.clone(),
    })
    .expect("clean pack should succeed");
    fs::read(&out).unwrap()
}

#[test]
fn verify_rejects_archive_with_prepended_bytes() {
    // Phase 4 round-4 (SFX/preamble carrier): prepending arbitrary bytes before a valid archive leaves
    // it parseable (zip crate resolves the central directory regardless of prefix) while carrying
    // plaintext the verifier never scans. The layout invariant rejects archive.offset() != 0.
    let body = b"payload";
    let clean = clean_gate_style_zip("a.txt", body);
    let mut forged = Vec::with_capacity(clean.len() + 16);
    forged.extend_from_slice(b"PREPENDED-PLAINTEXT-XX"); // plaintext carrier, not a scanned member
    forged.extend_from_slice(&clean);
    let out = temp_dir("preamble_out").join("forged.zip");
    fs::write(&out, &forged).unwrap();
    let reason = verify_archive_upload(&out)
        .expect_err("archive with prepended bytes must be rejected")
        .reason;
    assert_eq!(reason, PackFailureReason::VerifyFailed);
}

#[test]
fn verify_rejects_divergent_local_header_filename() {
    // Phase 4 round-4 (local-header filename carrier): the zip crate resolves the member identity from
    // the CENTRAL directory and ignores the local-header filename, so a forger can put plaintext in the
    // local name while keeping the central name + manifest clean. The layout invariant compares the
    // local filename bytes against the central filename bytes and rejects a mismatch.
    let body = b"payload";
    let mut bytes = clean_gate_style_zip("a.txt", body);
    // The local file header is at offset 0. Its fixed prefix is 30 bytes; the filename field is bytes
    // [30..30+name_len]. Patch the local filename 'a' -> 'A' (same length; the central name stays
    // "a.txt" so the verifier's manifest cross-check passes, isolating the LOCAL-name divergence).
    assert_eq!(&bytes[30..35], b"a.txt");
    bytes[30] = b'A';
    let out = temp_dir("localname_out").join("forged.zip");
    fs::write(&out, &bytes).unwrap();
    let reason = verify_archive_upload(&out)
        .expect_err("archive with a divergent local-header filename must be rejected")
        .reason;
    assert_eq!(reason, PackFailureReason::VerifyFailed);
}

#[test]
fn verify_rejects_terminal_slack_before_central_directory() {
    // Phase 4 round-5 fix #2: a forger can place plaintext between the last member's compressed data
    // and the central directory, then patch the EOCD's central-directory offset so the zip crate still
    // parses. The layout invariant requires central_directory_start == end-of-last-member. We
    // construct that here: take a clean gate archive, splice N slack bytes at the central-directory
    // offset, shift the CD + EOCD, and patch the EOCD's cd-offset field.
    let body = b"payload-payload-payload";
    let bytes = clean_gate_style_zip("a.txt", body);
    // Locate the EOCD (last 22 bytes, commentless for a gate archive) and read the cd-offset.
    let eocd_off = bytes.len() - 22;
    let cd_off = u32::from_le_bytes([
        bytes[eocd_off + 16],
        bytes[eocd_off + 17],
        bytes[eocd_off + 18],
        bytes[eocd_off + 19],
    ]);
    let slack = b"SLACK-CARRIER-PLAINTEXT";
    let mut forged = Vec::with_capacity(bytes.len() + slack.len());
    forged.extend_from_slice(&bytes[..cd_off as usize]);
    forged.extend_from_slice(slack);
    forged.extend_from_slice(&bytes[cd_off as usize..eocd_off]);
    // EOCD copy with patched cd-offset (+ slack.len()).
    let mut eocd = bytes[eocd_off..].to_vec();
    let new_cd_off = cd_off as usize + slack.len();
    eocd[16..20].copy_from_slice(&(new_cd_off as u32).to_le_bytes());
    forged.extend_from_slice(&eocd);
    let out = temp_dir("termslack_out").join("forged.zip");
    fs::write(&out, &forged).unwrap();
    let reason = verify_archive_upload(&out)
        .expect_err("archive with terminal slack before the central directory must be rejected")
        .reason;
    assert_eq!(reason, PackFailureReason::VerifyFailed);
}

#[test]
fn verify_rejects_central_header_with_non_gate_version() {
    // Phase 4 round-6 (central fixed-header carrier): the zip crate carries central version-made-by
    // bytes through without gate-canonical enforcement. Patch the central version-made-by host byte
    // (still a valid ZIP — the host system doesn't affect extraction) — the raw central walk must
    // reject it. The central file header begins at the EOCD-declared cd offset; version-made-by is
    // bytes 4..6. The member's body/manifest still scan clean so ONLY the central-fixed-field divergence
    // triggers (isolating the central-walk check).
    let body = b"payload-payload-payload";
    let mut bytes = clean_gate_style_zip("a.txt", body);
    let eocd_off = bytes.len() - 22;
    let cd_off = u32::from_le_bytes([
        bytes[eocd_off + 16],
        bytes[eocd_off + 17],
        bytes[eocd_off + 18],
        bytes[eocd_off + 19],
    ]) as usize;
    // Corrupt the central version-made-by HOST byte (cd_off+5, high byte of the u16 host<<8|version):
    // gate emits Unix (0x03); flip to a non-gate host (0x07). The version-low byte (cd_off+4) is
    // unchanged so the zip crate still parses cleanly — only the gate-canonical host check rejects.
    assert_eq!(bytes[cd_off + 5], 0x03);
    bytes[cd_off + 5] = 0x07;
    let out = temp_dir("cenversion_out").join("forged.zip");
    fs::write(&out, &bytes).unwrap();
    let reason = verify_archive_upload(&out)
        .expect_err("archive with a non-gate central version-made-by must be rejected")
        .reason;
    assert_eq!(reason, PackFailureReason::VerifyFailed);
}
