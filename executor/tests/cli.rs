use executor::{
    build_brief, build_github_brief, collect_attachments, collect_handoff_attachments, config_port,
    implement, resolve_base_url_with_config, write_disclosure, MAX_ATTACH_BYTES,
};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process;
use std::time::{SystemTime, UNIX_EPOCH};

#[test]
fn resolve_base_url_precedence_and_config_parse() {
    let dir = temp_dir("base-url");
    let cfg = dir.join("config.toml");
    fs::write(
        &cfg,
        "[client]\nport = 1111\n\n[server]\n# ignored\nport = 9999 # comment\n",
    )
    .unwrap();

    assert_eq!(config_port(&cfg), Some(9999));
    assert_eq!(
        resolve_base_url_with_config(Some("http://cli:1/"), Some("http://env:2/"), &cfg),
        "http://cli:1"
    );
    assert_eq!(
        resolve_base_url_with_config(None, Some("http://env:2/"), &cfg),
        "http://env:2"
    );
    assert_eq!(
        resolve_base_url_with_config(None, None, &cfg),
        "http://127.0.0.1:9999"
    );
    assert_eq!(
        resolve_base_url_with_config(None, None, &dir.join("missing.toml")),
        "http://127.0.0.1:8765"
    );
}

#[test]
fn build_brief_contains_requested_sections() {
    let contexts = vec!["context one".to_string(), "context two".to_string()];
    let validations = vec![
        "cargo test -p executor".to_string(),
        "cargo build".to_string(),
    ];
    let files = vec!["executor/src/lib.rs".to_string()];
    let brief = build_brief(
        "Port helper",
        "Implement the user goal.\n",
        &contexts,
        &validations,
        &files,
    );

    assert!(brief.starts_with("@GitHub @Google Drive\n\n"));
    assert!(brief.contains("# Implement: Port helper"));
    assert!(brief.contains("Implement the user goal."));
    assert!(brief.contains("- context one"));
    assert!(brief.contains("- context two"));
    assert!(brief.contains("- cargo test -p executor"));
    assert!(brief.contains("- cargo build"));
    assert!(brief.contains("- executor/src/lib.rs"));
    assert!(!brief.contains("State the actual model/version"));
}

#[test]
fn build_github_brief_uses_github_delivery_contract() {
    let brief = build_github_brief(
        "Port helper",
        "Implement the user goal.\n",
        &["context one".to_string()],
        &["cargo test -p executor".to_string()],
        &["git-tracked-project.zip".to_string()],
        Some("https://github.com/example-owner/project"),
        "main",
        "abc123",
        "example-owner",
    );

    assert!(brief.starts_with("@GitHub @Google Drive\n\n"));
    assert!(brief.contains("# Implement via GitHub: Port helper"));
    assert!(brief.contains("Repository: https://github.com/example-owner/project"));
    assert!(brief.contains("Branch to update: main"));
    assert!(brief.contains("Baseline commit already pushed by the local agent: abc123"));
    assert!(brief.contains("https://github.com/example-owner"));
    assert!(brief.contains("Implement the requested change directly in GitHub"));
    assert!(brief.contains("The local agent will run `git pull --ff-only`"));
    assert!(brief.contains("git-tracked-project.zip"));
    assert!(!brief.contains("unified diffs for EVERY changed file"));
    assert!(!brief.contains("sha256 table mapping"));
}

#[test]
fn collect_attachments_enforces_safety_gate() {
    let dir = temp_dir("attachments");
    let normal = dir.join("normal.txt");
    fs::write(&normal, "small text\n").unwrap();
    let accepted = collect_attachments(&[path_arg(&normal)], None).unwrap();
    assert_eq!(accepted, vec![fs::canonicalize(&normal).unwrap()]);

    #[cfg(unix)]
    {
        let link = dir.join("link.txt");
        std::os::unix::fs::symlink(&normal, &link).unwrap();
        let err = collect_attachments(&[path_arg(&link)], None).unwrap_err();
        assert_eq!(err.kind, "unsafe-attachment");
    }

    let oversize = dir.join("big.txt");
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&oversize)
        .unwrap();
    file.set_len(MAX_ATTACH_BYTES + 1).unwrap();
    let err = collect_attachments(&[path_arg(&oversize)], None).unwrap_err();
    assert_eq!(err.kind, "attachment-too-large");

    let binary = dir.join("binary.txt");
    fs::write(&binary, b"abc\0def").unwrap();
    let err = collect_attachments(&[path_arg(&binary)], None).unwrap_err();
    assert_eq!(err.kind, "binary-attachment");

    let sensitive_dir = dir.join("node_modules");
    fs::create_dir_all(&sensitive_dir).unwrap();
    let sensitive_file = sensitive_dir.join("pkg.txt");
    fs::write(&sensitive_file, "not uploaded\n").unwrap();
    let err = collect_attachments(&[path_arg(&sensitive_file)], None).unwrap_err();
    assert_eq!(err.kind, "unsafe-attachment");

    let private_input = dir.join("credentials.env");
    fs::write(&private_input, "owner-provided private context\n").unwrap();
    let err = collect_attachments(&[path_arg(&private_input)], None).unwrap_err();
    assert_eq!(err.kind, "unsafe-attachment");
    assert_eq!(
        collect_handoff_attachments(&[path_arg(&private_input)], None).unwrap(),
        vec![fs::canonicalize(&private_input).unwrap()]
    );
}

#[test]
fn write_disclosure_includes_banner_files_and_sizes() {
    let dir = temp_dir("disclosure");
    let first = dir.join("a.txt");
    let second = dir.join("b.txt");
    fs::write(&first, "abc").unwrap();
    fs::write(&second, "12345").unwrap();
    let disclosure = write_disclosure(
        &dir,
        &[first.clone(), second.clone()],
        &["skipped.txt".to_string()],
        "http://daemon",
    )
    .unwrap();
    let text = fs::read_to_string(disclosure).unwrap();

    assert!(text.contains("EXTERNAL UPLOAD DISCLOSURE"));
    assert!(text.contains("Destination   : http://daemon -> webai-dispatch daemon -> ChatGPT"));
    assert!(text.contains(&format!("  - {}  (3 bytes)", first.display())));
    assert!(text.contains(&format!("  - {}  (5 bytes)", second.display())));
    assert!(text.contains("Omitted (1) [failed safety gate, NOT uploaded]:"));
    assert!(text.contains("  - skipped.txt"));
    assert!(text.contains(
        "Secret scan   : disabled for owner-trusted private GitHub handoff uploads; legacy --tmp may still run upload preflight"
    ));
}

#[test]
fn dry_run_writes_planned_files_without_http() {
    let dir = temp_dir("dry-run");
    let attach = dir.join("input.txt");
    let out = dir.join("run");
    fs::write(&attach, "source text\n").unwrap();

    let code = implement::main(vec![
        "--task".to_string(),
        "Dry run task".to_string(),
        "--attach".to_string(),
        path_arg(&attach),
        "--context".to_string(),
        "context line".to_string(),
        "--validation".to_string(),
        "echo ok".to_string(),
        "--out-dir".to_string(),
        path_arg(&out),
        "--base-url".to_string(),
        "http://127.0.0.1:1".to_string(),
        "--tmp".to_string(),
        "--dry-run".to_string(),
    ]);

    assert_eq!(code, 0);
    assert!(out.join("implement.md").is_file());
    assert!(out.join("disclosure.txt").is_file());
    assert!(out.join("planned-submit.json").is_file());
    assert!(out.join("final-summary.json").is_file());
    assert!(!out.join("submitted-task.json").exists());

    let brief = fs::read_to_string(out.join("implement.md")).unwrap();
    assert!(brief.contains("Dry run task"));
    assert!(brief.contains("- context line"));
    assert!(brief.contains("- echo ok"));

    let planned = fs::read_to_string(out.join("planned-submit.json")).unwrap();
    assert!(planned.contains("http://127.0.0.1:1"));
    assert!(planned.contains("input.txt"));
}

#[test]
fn dry_run_accepts_equals_flag_syntax() {
    // argparse-style `--flag=value` must work the same as `--flag value`, and a
    // value on a boolean flag must be rejected as bad-args.
    let dir = temp_dir("eq-syntax");
    let out = dir.join("run");

    let code = implement::main(vec![
        "--task=Equals task".to_string(),
        "--out-dir".to_string(),
        path_arg(&out),
        "--base-url=http://127.0.0.1:1".to_string(),
        "--tmp".to_string(),
        "--dry-run".to_string(),
    ]);
    assert_eq!(code, 0);
    let brief = fs::read_to_string(out.join("implement.md")).unwrap();
    assert!(brief.contains("Equals task"));
    let planned = fs::read_to_string(out.join("planned-submit.json")).unwrap();
    assert!(planned.contains("http://127.0.0.1:1"));

    // a value attached to a boolean flag is rejected (exit 2 = error)
    let bad = implement::main(vec![
        "--task".to_string(),
        "x".to_string(),
        "--dry-run=now".to_string(),
        "--out-dir".to_string(),
        path_arg(&dir.join("run2")),
    ]);
    assert_eq!(bad, 2);
}

#[test]
fn default_implement_requires_worktree_unless_tmp() {
    let dir = temp_dir("default-needs-worktree");
    let out = dir.join("run");

    let code = implement::main(vec![
        "--task".to_string(),
        "Default handoff".to_string(),
        "--out-dir".to_string(),
        path_arg(&out),
        "--base-url".to_string(),
        "http://127.0.0.1:1".to_string(),
        "--dry-run".to_string(),
    ]);

    assert_eq!(code, 2);
    assert!(!out.join("planned-submit.json").exists());
}

#[test]
fn dry_run_default_implement_uses_github_archive() {
    let dir = temp_dir("github-dry-run");
    let repo = dir.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "t@example.com"]);
    git(&["config", "user.name", "Tester"]);
    fs::write(repo.join("src.txt"), "tracked\n").unwrap();
    git(&["add", "src.txt"]);
    git(&["commit", "-qm", "init"]);

    let extra_attach = dir.join("context.txt");
    fs::write(&extra_attach, "non-repository context\n").unwrap();
    let out = dir.join("run");
    let code = implement::main(vec![
        "--task".to_string(),
        "Default GitHub handoff".to_string(),
        "--worktree".to_string(),
        path_arg(&repo),
        "--attach".to_string(),
        path_arg(&extra_attach),
        "--out-dir".to_string(),
        path_arg(&out),
        "--base-url".to_string(),
        "http://127.0.0.1:1".to_string(),
        "--dry-run".to_string(),
    ]);

    assert_eq!(code, 0);
    assert!(out.join("git-tracked-project.zip").is_file());
    let brief = fs::read_to_string(out.join("implement.md")).unwrap();
    assert!(brief.contains("# Implement via GitHub"));
    assert!(brief.contains("git-tracked-project.zip"));
    assert!(brief.contains("Do NOT create or attach a zip"));
    let planned = fs::read_to_string(out.join("planned-submit.json")).unwrap();
    assert!(planned.contains("git-tracked-project.zip"));
    assert!(
        planned.contains("context.txt"),
        "GitHub handoff must retain explicit non-repository attachments: {planned}"
    );

    let gdrive_out = dir.join("gdrive-run");
    let code = implement::main(vec![
        "--task".to_string(),
        "Connector-prefetch handoff".to_string(),
        "--worktree".to_string(),
        path_arg(&repo),
        "--github-gdrive".to_string(),
        "--gdrive-ref".to_string(),
        "large.bin".to_string(),
        "--out-dir".to_string(),
        path_arg(&gdrive_out),
        "--base-url".to_string(),
        "http://127.0.0.1:1".to_string(),
        "--dry-run".to_string(),
    ]);
    assert_eq!(code, 0);
    let prefetch = fs::read_to_string(gdrive_out.join("implement.md")).unwrap();
    assert!(prefetch.starts_with("@GitHub\n\n"));
    assert!(prefetch.contains("# Prepare the pushed GitHub baseline"));
    assert!(!gdrive_out.join("git-tracked-project.zip").exists());
    let planned = fs::read_to_string(gdrive_out.join("planned-submit.json")).unwrap();
    assert!(planned.contains("\"model\": \"chatgpt-thinking-max\""));
    assert!(planned.contains("\"handoff_turns\": 4"));

    let github_only_out = dir.join("github-only-run");
    let code = implement::main(vec![
        "--task".to_string(),
        "Three-turn GitHub handoff".to_string(),
        "--worktree".to_string(),
        path_arg(&repo),
        "--github-gdrive".to_string(),
        "--out-dir".to_string(),
        path_arg(&github_only_out),
        "--base-url".to_string(),
        "http://127.0.0.1:1".to_string(),
        "--dry-run".to_string(),
    ]);
    assert_eq!(code, 0);
    assert!(!github_only_out.join("git-tracked-project.zip").exists());
    let planned = fs::read_to_string(github_only_out.join("planned-submit.json")).unwrap();
    assert!(planned.contains("\"handoff_turns\": 3"));
}

#[test]
fn dry_run_worktree_review_uses_one_git_tracked_archive() {
    let dir = temp_dir("review-git-snapshot");
    let repo = dir.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "t@example.com"]);
    git(&["config", "user.name", "Tester"]);
    fs::create_dir_all(repo.join("gate/src")).unwrap();
    fs::write(repo.join("gate/src/secret.rs"), "pub fn scan() {}\n").unwrap();
    fs::write(repo.join("README.md"), "tracked\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "init"]);

    let out = dir.join("run");
    let code = implement::main(vec![
        "--mode".to_string(),
        "review".to_string(),
        "--task".to_string(),
        "Review the repository".to_string(),
        "--worktree".to_string(),
        path_arg(&repo),
        "--out-dir".to_string(),
        path_arg(&out),
        "--base-url".to_string(),
        "http://127.0.0.1:1".to_string(),
        "--dry-run".to_string(),
    ]);

    assert_eq!(code, 0);
    assert!(out.join("git-tracked-project.zip").is_file());
    let planned: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(out.join("planned-submit.json")).unwrap())
            .unwrap();
    assert_eq!(
        planned["attachments"],
        serde_json::json!(["git-tracked-project.zip"])
    );
    assert_eq!(planned["model"], "chatgpt-pro");
    let brief = fs::read_to_string(out.join("implement.md")).unwrap();
    assert!(brief.contains("# Review:"));
    assert!(brief.contains("git-tracked-project.zip"));
    assert!(brief.contains("Local baseline preparation — expected behavior"));
    assert!(brief.contains("Baseline HEAD:"));
    assert!(brief.contains("caller-side publication is intentional"));
    assert!(brief.contains("From this point onward the review is read-only"));
    assert!(!brief.contains("# Implement via GitHub:"));
}

#[test]
fn completed_resume_reuses_final_summary_without_worktree_or_network() {
    let dir = temp_dir("completed-resume");
    let out = dir.join("run");
    fs::create_dir_all(&out).unwrap();
    fs::write(
        out.join("final-summary.json"),
        r#"{"status":"done","validations":[{"ok":true}]}"#,
    )
    .unwrap();

    let code = implement::main(vec!["--resume".to_string(), path_arg(&out)]);
    assert_eq!(code, 0);

    fs::write(
        out.join("final-summary.json"),
        r#"{"status":"done","validations":[{"ok":false}]}"#,
    )
    .unwrap();
    let code = implement::main(vec!["--resume".to_string(), path_arg(&out)]);
    assert_eq!(code, 4);

    fs::write(
        out.join("final-summary.json"),
        r#"{"status":"done","reply_chars":0,"conversation_url":null}"#,
    )
    .unwrap();
    let code = implement::main(vec!["--resume".to_string(), path_arg(&out)]);
    assert_eq!(
        code, 2,
        "an empty text summary must not be replayed as success"
    );
}

#[test]
fn confirmed_runner_timeout_is_not_reported_as_an_empty_review_success() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let responses = [
            r#"{"task_id":"task-timeout","capability":"cap-timeout"}"#,
            r#"{"task_id":"task-timeout","status":"confirmed","provider":"chatgpt","model_alias":"chatgpt-pro","result_role":"final","outcome":"error","model_id":null,"result_text":null,"error_kind":"runner_timeout","error_message":"runner timed out after 90s","out_dir":null}"#,
        ];
        for response in responses {
            let (mut stream, _) = listener.accept().unwrap();
            read_request(&mut stream);
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                response.len(),
                response,
            )
            .unwrap();
        }
    });

    let dir = temp_dir("confirmed-timeout");
    let out = dir.join("run");
    let code = implement::main(vec![
        "--mode".to_string(),
        "review".to_string(),
        "--task".to_string(),
        "Review this input".to_string(),
        "--tmp".to_string(),
        "--out-dir".to_string(),
        path_arg(&out),
        "--base-url".to_string(),
        format!("http://{addr}"),
    ]);
    server.join().unwrap();

    assert_eq!(code, 2);
    let summary: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(out.join("final-summary.json")).unwrap()).unwrap();
    assert_eq!(summary["status"], "error");
    assert_eq!(summary["error_kind"], "runner_timeout");
    assert_eq!(summary["error_message"], "runner timed out after 90s");
    assert!(!out.join("reply.md").exists());
}

#[test]
fn persistent_review_requires_a_canonical_conversation_identity() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let responses = [
            r#"{"task_id":"task-no-url","capability":"cap-no-url"}"#,
            r#"{"task_id":"task-no-url","status":"done","provider":"chatgpt","model_alias":"chatgpt-pro","result_role":"final","outcome":"success","model_id":null,"result_text":"review text","error_kind":null,"error_message":null,"out_dir":null}"#,
        ];
        for response in responses {
            let (mut stream, _) = listener.accept().unwrap();
            read_request(&mut stream);
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                response.len(),
                response,
            )
            .unwrap();
        }
    });

    let dir = temp_dir("persistent-no-url");
    let out = dir.join("run");
    let code = implement::main(vec![
        "--mode".to_string(),
        "review".to_string(),
        "--task".to_string(),
        "Review this input".to_string(),
        "--out-dir".to_string(),
        path_arg(&out),
        "--base-url".to_string(),
        format!("http://{addr}"),
    ]);
    server.join().unwrap();

    assert_eq!(code, 2);
    let summary: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(out.join("final-summary.json")).unwrap()).unwrap();
    assert_eq!(summary["status"], "error");
    assert_eq!(summary["error_kind"], "conversation-identity-missing");
    assert!(!out.join("reply.md").exists());
}

fn read_request(stream: &mut TcpStream) {
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        let read = stream.read(&mut buffer).unwrap_or(0);
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..read]);
        let Some(header_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&bytes[..header_end + 4]);
        let content_length = headers
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")?
                    .trim()
                    .parse::<usize>()
                    .ok()
            })
            .unwrap_or(0);
        if bytes.len() >= header_end + 4 + content_length {
            break;
        }
    }
}

#[test]
fn dry_run_overview_submits_absolute_archive_path_not_basename() {
    // Regression: the daemon opens each attachment by the path the executor sends and
    // resolves a relative one against ITS OWN cwd. An overview must therefore submit the
    // ABSOLUTE archive path, not the display basename (which produced a live
    // upload-exfil-blocked "not-regular-file" against ~/.webai-dispatch/<basename>).
    let dir = temp_dir("ovw-abs");
    let repo = dir.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let st = process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(st.status.success(), "git {args:?} failed");
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "t@example.com"]);
    git(&["config", "user.name", "t"]);
    fs::write(repo.join("README.md"), "hello\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);

    let out = dir.join("run");
    let code = implement::main(vec![
        "--mode".to_string(),
        "overview".to_string(),
        "--attach-dir".to_string(),
        path_arg(&repo),
        "--task".to_string(),
        "overview".to_string(),
        "--out-dir".to_string(),
        path_arg(&out),
        "--base-url".to_string(),
        "http://127.0.0.1:1".to_string(),
        "--dry-run".to_string(),
    ]);
    assert_eq!(code, 0);

    let planned = fs::read_to_string(out.join("planned-submit.json")).unwrap();
    assert!(
        planned.contains("submit_attachment_paths"),
        "planned exposes the submit paths"
    );
    let planned_json: serde_json::Value = serde_json::from_str(&planned).unwrap();
    let submit_path = planned_json["submit_attachment_paths"][0]
        .as_str()
        .expect("planned submit attachment path");
    assert!(
        Path::new(submit_path).is_absolute(),
        "daemon needs the ABSOLUTE archive path: {planned}"
    );
    // The human-facing display list stays the clean basename.
    assert!(planned.contains("\"workspace.webai-archive\""));
}

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = env::temp_dir().join(format!("executor-{name}-{}-{nanos}", process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn path_arg(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}
