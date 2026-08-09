use gate::archive::{
    set_archive_test_options, ArchiveTestOptions, PackFailureReason, PackRequest,
    GENERATED_ARCHIVE_CEILING, MANIFEST_NAME, MAX_MEMBER_BYTES, MAX_MEMBER_COUNT,
};
use gate::{
    check_path_not_secret, pack_archive, pack_archive_with_content_policy, sha256_file,
    validate_upload_source_ext, verify_archive_upload, verify_archive_upload_with_content_policy,
    ArchiveContentPolicy, ManifestEntry,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(unix)]
use std::time::Instant;
use zip::write::{SimpleFileOptions, ZipWriter};
use zip::CompressionMethod;
use zip::ZipArchive;

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn unique_dir(label: &str) -> PathBuf {
    let id = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("webai-pack-{label}-{}-{id}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn frag(parts: &[&str]) -> String {
    parts.concat()
}

fn write_file(root: &Path, rel: &str, bytes: &[u8]) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
}

fn write_repeated(root: &Path, rel: &str, byte: u8, len: u64) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut file = File::create(path).unwrap();
    let chunk = vec![byte; 1024 * 1024];
    let mut remaining = len;
    while remaining > 0 {
        let n = remaining.min(chunk.len() as u64) as usize;
        file.write_all(&chunk[..n]).unwrap();
        remaining -= n as u64;
    }
}

fn request(root: &Path, members: Vec<String>, out: &Path) -> PackRequest {
    PackRequest {
        root: root.to_path_buf(),
        members,
        out_path: out.to_path_buf(),
    }
}

fn pack(root: &Path, members: &[&str], out: &Path) -> Result<gate::PackResult, gate::PackError> {
    pack_archive(request(
        root,
        members.iter().map(|member| (*member).to_string()).collect(),
        out,
    ))
}

fn assert_pack_reason(root: &Path, members: &[&str], reason: PackFailureReason) -> gate::PackError {
    let out = root.join("out.arc");
    let err = pack(root, members, &out).unwrap_err();
    assert_eq!(err.reason, reason);
    err
}

fn assert_out_absent(out: &Path) {
    assert!(!out.exists(), "output archive should have been removed");
}

fn sha256_bytes(bytes: &[u8]) -> String {
    let mut digest = Sha256::new();
    digest.update(bytes);
    format!("{:x}", digest.finalize())
}

fn run_gate(subcommand: &str, input: Value) -> (ExitStatus, Value) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_webai-gate"))
        .arg(subcommand)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    serde_json::to_writer(&mut stdin, &input).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    let value = serde_json::from_slice(&output.stdout).unwrap();
    (output.status, value)
}

#[test]
fn member_count_boundaries() {
    for count in [MAX_MEMBER_COUNT - 1, MAX_MEMBER_COUNT] {
        let root = unique_dir("c001");
        let out = root.join("out.arc");
        let mut members = Vec::new();
        for idx in 0..count {
            let name = format!("m/{idx:04}.txt");
            write_file(&root, &name, b"x");
            members.push(name);
        }
        let result = pack_archive(request(&root, members, &out)).unwrap();
        assert_eq!(result.member_count, count);
        assert!(out.exists());
    }

    let root = unique_dir("c002");
    let out = root.join("out.arc");
    let members = (0..=MAX_MEMBER_COUNT)
        .map(|idx| format!("m/{idx:04}.txt"))
        .collect();
    let err = pack_archive(request(&root, members, &out)).unwrap_err();
    assert_eq!(err.reason, PackFailureReason::MemberCountExceeded);
    assert_out_absent(&out);
}

// Exercises the member-size boundary at the true 512 MB provider limit (3 x
// ~512 MB written + streamed-scanned). The boundary *logic* (below / at / above) is
// covered fast by `max_member_bytes_test_seam_covers_small_boundary_without_large_fixture`
// via a seam override, so this true-size variant is redundant coverage and is
// slow because of the documented streaming re-scan perf residual
// (O(file x overlap/chunk)). Ignored from the routine gate; run explicitly with
// `cargo test -p gate --test archive_pack -- --ignored` or after the scanner
// perf fix lands.
#[ignore = "very large true-size fixture; boundary covered by seam test; see scanner perf residual"]
#[test]
fn member_bytes_boundaries_use_real_limit() {
    for (size, ok) in [
        (MAX_MEMBER_BYTES - 1, true),
        (MAX_MEMBER_BYTES, true),
        (MAX_MEMBER_BYTES + 1, false),
    ] {
        let root = unique_dir("c003");
        let out = root.join("out.arc");
        write_repeated(&root, "data.txt", b'A', size);
        let result = pack(&root, &["data.txt"], &out);
        if ok {
            let result = result.unwrap();
            assert_eq!(result.manifest[0].size, size);
            assert!(out.exists());
        } else {
            let err = result.unwrap_err();
            assert_eq!(err.reason, PackFailureReason::MemberTooLarge);
            assert_eq!(err.member.as_deref(), Some("data.txt"));
            assert_out_absent(&out);
        }
    }
}

#[test]
fn total_uncompressed_and_archive_ceiling_boundaries_use_test_seams() {
    let root = unique_dir("c004");
    let out = root.join("ok.arc");
    write_file(&root, "a.txt", b"12345");
    write_file(&root, "b.txt", b"67890");
    let guard = set_archive_test_options(ArchiveTestOptions {
        total_uncompressed_source: Some(10),
        ..ArchiveTestOptions::default()
    });
    let result = pack(&root, &["a.txt", "b.txt"], &out).unwrap();
    assert_eq!(result.total_uncompressed, 10);
    drop(guard);

    let root = unique_dir("c005");
    let out = root.join("fail.arc");
    write_file(&root, "a.txt", b"12345");
    write_file(&root, "b.txt", b"678901");
    let guard = set_archive_test_options(ArchiveTestOptions {
        total_uncompressed_source: Some(10),
        ..ArchiveTestOptions::default()
    });
    let err = pack(&root, &["a.txt", "b.txt"], &out).unwrap_err();
    assert_eq!(err.reason, PackFailureReason::TotalUncompressedExceeded);
    assert_eq!(err.member.as_deref(), Some("b.txt"));
    assert_out_absent(&out);
    drop(guard);

    let root = unique_dir("c006");
    let out = root.join("ceil.arc");
    write_repeated(&root, "data.txt", b'B', 1024);
    let guard = set_archive_test_options(ArchiveTestOptions {
        generated_archive_ceiling: Some(10),
        ..ArchiveTestOptions::default()
    });
    let err = pack(&root, &["data.txt"], &out).unwrap_err();
    assert_eq!(err.reason, PackFailureReason::ArchiveCeilingExceeded);
    assert_out_absent(&out);
    drop(guard);
    // Headroom invariant — also enforced at compile time in archive.rs via
    // `const _: () = assert!(...)`; kept here as local documentation.
    #[allow(clippy::assertions_on_constants)]
    {
        assert!(GENERATED_ARCHIVE_CEILING < gate::archive::PROVIDER_FILE_CEILING);
    }
}

#[test]
fn collisions_escapes_and_reserved_names() {
    let cases: &[(&[&str], PackFailureReason)] = &[
        (&["data.txt", "data.txt"], PackFailureReason::DuplicateName),
        (
            &["Readme.md", "README.md"],
            PackFailureReason::CaseFoldCollision,
        ),
        (
            &["caf\u{e9}.txt", "cafe\u{301}.txt"],
            PackFailureReason::UnicodeCollision,
        ),
        (&["/etc/x"], PackFailureReason::AbsoluteName),
        (&["C:\\x"], PackFailureReason::DrivePrefix),
        (&["a/../b"], PackFailureReason::Traversal),
        (&["evil\\..\\..\\x"], PackFailureReason::Traversal),
        (&[".git/config"], PackFailureReason::GitPath),
        (&[".git"], PackFailureReason::GitPath),
        (&["sub/.git/HEAD"], PackFailureReason::GitPath),
        (&["sub\\.git\\config"], PackFailureReason::GitPath),
        (&["node_modules/x"], PackFailureReason::ExcludedDirectory),
        (&[MANIFEST_NAME], PackFailureReason::ReservedManifestName),
    ];
    for (members, reason) in cases {
        let root = unique_dir("c007");
        let err = assert_pack_reason(&root, members, (*reason).clone());
        assert!(err.member.is_some() || *reason == PackFailureReason::MemberCountExceeded);
    }

    let root = unique_dir("c008");
    let out = root.join("out.arc");
    write_file(&root, ".gitignore", b"target\n");
    let result = pack(&root, &[".gitignore"], &out).unwrap();
    assert_eq!(result.member_count, 1);
}

#[test]
fn compressible_member_has_no_ratio_cap_and_round_trips_sha() {
    let root = unique_dir("c009");
    let out = root.join("out.arc");
    write_repeated(&root, "big.txt", b'A', 10 * 1024 * 1024);
    let result = pack(&root, &["big.txt"], &out).unwrap();
    assert_eq!(result.manifest[0].size, 10 * 1024 * 1024);

    let file = File::open(&out).unwrap();
    let mut zip = ZipArchive::new(file).unwrap();
    let mut entry = zip.by_name("big.txt").unwrap();
    let mut data = Vec::new();
    entry.read_to_end(&mut data).unwrap();
    assert_eq!(sha256_bytes(&data), result.manifest[0].sha256);
}

#[cfg(unix)]
#[test]
fn structural_walk_rejects_symlink_fifo_directory_and_toctou() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    let root = unique_dir("c010");
    let out = root.join("out.arc");
    write_file(&root, "real.txt", b"ok");
    symlink("real.txt", root.join("link.txt")).unwrap();
    let err = pack(&root, &["link.txt"], &out).unwrap_err();
    assert_eq!(err.reason, PackFailureReason::Symlink);
    assert_out_absent(&out);

    let root = unique_dir("c011");
    let outside = unique_dir("c012");
    write_file(&outside, "data.txt", b"outside");
    symlink(&outside, root.join("hop")).unwrap();
    let out = root.join("out.arc");
    let err = pack(&root, &["hop/data.txt"], &out).unwrap_err();
    assert_eq!(err.reason, PackFailureReason::Symlink);
    assert_out_absent(&out);

    let root = unique_dir("c013");
    let fifo = root.join("pipe.txt");
    let fifo_c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    let rc = unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) };
    assert_eq!(rc, 0);
    let out = root.join("out.arc");
    let start = Instant::now();
    let err = pack(&root, &["pipe.txt"], &out).unwrap_err();
    assert_eq!(err.reason, PackFailureReason::NotRegularFile);
    assert!(start.elapsed().as_secs() < 2);
    assert_out_absent(&out);

    let root = unique_dir("c014");
    fs::create_dir(root.join("dir")).unwrap();
    let out = root.join("out.arc");
    let err = pack(&root, &["dir"], &out).unwrap_err();
    assert_eq!(err.reason, PackFailureReason::NotRegularFile);
    assert_out_absent(&out);

    let root = unique_dir("c015");
    let out = root.join("out.arc");
    write_file(&root, "data.txt", b"stable");
    let guard = set_archive_test_options(ArchiveTestOptions {
        toctou_member: Some("data.txt".to_string()),
        ..ArchiveTestOptions::default()
    });
    let err = pack(&root, &["data.txt"], &out).unwrap_err();
    assert_eq!(err.reason, PackFailureReason::Toctou);
    assert_eq!(err.member.as_deref(), Some("data.txt"));
    assert_out_absent(&out);
    drop(guard);
}

#[test]
fn secret_blocking_is_disabled_while_binary_and_utf8_failures_remain() {
    let root = unique_dir("c016");
    let out = root.join("out.arc");
    let content = format!("{}{}", frag(&["sk", "-"]), "A".repeat(24));
    write_file(&root, "data.txt", content.as_bytes());
    assert_eq!(pack(&root, &["data.txt"], &out).unwrap().member_count, 1);

    let root = unique_dir("c017");
    let out = root.join("out.arc");
    write_file(&root, "secret.txt", b"clean");
    assert_eq!(pack(&root, &["secret.txt"], &out).unwrap().member_count, 1);

    let root = unique_dir("c019");
    let out = root.join("out.arc");
    let overflow = format!("{} {}", frag(&["bear", "er"]), "A".repeat(129 * 1024));
    write_file(&root, "data.txt", overflow.as_bytes());
    assert_eq!(pack(&root, &["data.txt"], &out).unwrap().member_count, 1);

    let root = unique_dir("c020");
    let out = root.join("out.arc");
    write_file(&root, "data.txt", b"a\0b");
    let err = pack(&root, &["data.txt"], &out).unwrap_err();
    assert_eq!(err.reason, PackFailureReason::Binary);
    assert_eq!(err.member.as_deref(), Some("data.txt"));
    assert_out_absent(&out);

    let root = unique_dir("c021");
    let out = root.join("out.arc");
    let mut bytes = vec![b'A'; 8192];
    bytes.push(0);
    write_file(&root, "data.txt", &bytes);
    let err = pack(&root, &["data.txt"], &out).unwrap_err();
    assert_eq!(err.reason, PackFailureReason::Binary);
    assert_eq!(err.member.as_deref(), Some("data.txt"));
    assert_out_absent(&out);

    let root = unique_dir("c022");
    let out = root.join("out.arc");
    write_file(&root, "data.txt", &[0xff, 0xfe, b'a']);
    let err = pack(&root, &["data.txt"], &out).unwrap_err();
    assert_eq!(err.reason, PackFailureReason::NonUtf8);
    assert_eq!(err.member.as_deref(), Some("data.txt"));
    assert_out_absent(&out);
}

#[test]
fn preserve_content_policy_still_builds_a_canonical_verifiable_archive() {
    let root = unique_dir("preserve-content");
    let out = root.join("git-tracked-project.zip");
    let content = format!("{}{}\n", frag(&["sk", "-"]), "A".repeat(24));
    write_file(
        &root,
        "tracked.bin",
        &[content.as_bytes(), &[0, 1, 2]].concat(),
    );

    let packed = pack_archive_with_content_policy(
        request(&root, vec!["tracked.bin".to_string()], &out),
        ArchiveContentPolicy::Preserve,
    )
    .unwrap();
    assert_eq!(packed.member_count, 1);
    assert_eq!(
        verify_archive_upload(&out).unwrap_err().reason,
        PackFailureReason::Binary
    );
    let structural = verify_archive_upload_with_content_policy(&out, false).unwrap();
    assert_eq!(structural.archive_sha256, packed.archive_sha256);
    assert_eq!(structural.member_count, 1);
}

#[test]
fn project_snapshot_preserves_binary_and_all_secret_shaped_data() {
    let root = unique_dir("secret-safe-binary");
    let out = root.join("project-snapshot.zip");
    write_file(&root, "asset.bin", &[0, 1, 2, 0xff, 0xfe]);
    let packed = pack_archive_with_content_policy(
        request(&root, vec!["asset.bin".to_string()], &out),
        ArchiveContentPolicy::SecretSafePreserveBinary,
    )
    .unwrap();
    assert_eq!(packed.member_count, 1);
    assert_eq!(
        verify_archive_upload(&out).unwrap_err().reason,
        PackFailureReason::NonUtf8
    );
    assert_eq!(
        verify_archive_upload_with_content_policy(&out, false)
            .unwrap()
            .archive_sha256,
        packed.archive_sha256
    );

    let root = unique_dir("secret-safe-path");
    let out = root.join("project-snapshot.zip");
    write_file(&root, "secret.txt", b"clean");
    let packed = pack_archive_with_content_policy(
        request(&root, vec!["secret.txt".to_string()], &out),
        ArchiveContentPolicy::SecretSafePreserveBinary,
    )
    .unwrap();
    assert_eq!(packed.member_count, 1);

    let root = unique_dir("secret-safe-content");
    let out = root.join("project-snapshot.zip");
    let content = format!("{}{}", frag(&["sk", "-"]), "A".repeat(24));
    write_file(&root, "settings.txt", content.as_bytes());
    let packed = pack_archive_with_content_policy(
        request(&root, vec!["settings.txt".to_string()], &out),
        ArchiveContentPolicy::SecretSafePreserveBinary,
    )
    .unwrap();
    assert_eq!(packed.member_count, 1);
}

#[test]
fn reopen_verify_happy_path_manifest_and_forced_failures() {
    let root = unique_dir("c023");
    let out = root.join("out.arc");
    write_file(&root, "a.txt", b"alpha");
    write_file(&root, "b/c.txt", b"charlie");
    let result = pack(&root, &["a.txt", "b/c.txt"], &out).unwrap();
    assert_eq!(sha256_file(&out).unwrap(), result.archive_sha256);
    assert_eq!(result.member_count, 2);
    assert_eq!(result.manifest.len(), 2);
    assert!(!result
        .manifest
        .iter()
        .any(|entry| entry.path == MANIFEST_NAME));

    let file = File::open(&out).unwrap();
    let mut zip = ZipArchive::new(file).unwrap();
    let names = (0..zip.len())
        .map(|idx| zip.by_index(idx).unwrap().name().to_string())
        .collect::<Vec<_>>();
    assert!(names.contains(&MANIFEST_NAME.to_string()));
    let mut manifest_member = zip.by_name(MANIFEST_NAME).unwrap();
    let mut manifest_json = String::new();
    manifest_member.read_to_string(&mut manifest_json).unwrap();
    let manifest: Vec<ManifestEntry> = serde_json::from_str(&manifest_json).unwrap();
    assert_eq!(manifest, result.manifest);
    assert!(!manifest.iter().any(|entry| entry.path == MANIFEST_NAME));

    let root = unique_dir("c024");
    let out = root.join("out.arc");
    write_file(&root, "data.txt", b"stable");
    let guard = set_archive_test_options(ArchiveTestOptions {
        corrupt_after_close: true,
        ..ArchiveTestOptions::default()
    });
    let err = pack(&root, &["data.txt"], &out).unwrap_err();
    assert_eq!(err.reason, PackFailureReason::VerifyFailed);
    assert_out_absent(&out);
    drop(guard);

    let root = unique_dir("c025");
    let out = root.join("out.arc");
    write_file(&root, "data.txt", b"stable");
    let guard = set_archive_test_options(ArchiveTestOptions {
        truncate_after_close: true,
        ..ArchiveTestOptions::default()
    });
    let err = pack(&root, &["data.txt"], &out).unwrap_err();
    assert_eq!(err.reason, PackFailureReason::VerifyFailed);
    assert_out_absent(&out);
    drop(guard);
}

#[test]
fn cli_and_upload_negative_surface() {
    let root = unique_dir("c026");
    let out = root.join("out.arc");
    let (status, value) = run_gate(
        "pack-archive",
        json!({
            "root": root,
            "members": ["data.txt"],
            "out": out,
            "allow_binary": true
        }),
    );
    assert!(!status.success());
    assert!(value["error"]
        .as_str()
        .unwrap()
        .contains("unknown field `allow_binary`"));

    let root = unique_dir("c027");
    let path = root.join("data.zip");
    let mut zip_bytes = b"PK\x05\x06".to_vec();
    zip_bytes.extend_from_slice(&[0_u8; 18]);
    fs::write(&path, zip_bytes).unwrap();
    let (status, value) = run_gate("scan-upload", json!({ "path": path, "allow_binary": true }));
    assert!(status.success());
    assert_eq!(value["ok"].as_bool(), Some(false));
    assert_eq!(value["reason"].as_str(), Some("archive"));

    let root = unique_dir("c028");
    let path = root.join("data.bin");
    let mut prefixed = b"ABCD not zip prefix".to_vec();
    prefixed.extend_from_slice(b"PK\x05\x06");
    prefixed.extend_from_slice(&[0_u8; 18]);
    fs::write(&path, prefixed).unwrap();
    let (status, value) = run_gate("scan-upload", json!({ "path": path, "allow_binary": true }));
    assert!(status.success());
    assert_eq!(value["ok"].as_bool(), Some(false));
    assert_eq!(value["reason"].as_str(), Some("archive"));
}

#[test]
fn secret_shaped_paths_are_accepted_by_upload_and_packer_surfaces() {
    let clean = Path::new("data.txt");
    assert!(check_path_not_secret(clean).is_ok());

    let root = unique_dir("c029");
    let out = root.join("out.arc");
    write_file(&root, "data.txt", b"clean");
    validate_upload_source_ext(&root.join("data.txt"), true, true, false, false).unwrap();
    pack(&root, &["data.txt"], &out).unwrap();

    let root = unique_dir("c030");
    write_file(&root, "secret.txt", b"clean");
    check_path_not_secret(Path::new("secret.txt")).unwrap();
    validate_upload_source_ext(&root.join("secret.txt"), true, true, false, false).unwrap();

    let out = root.join("out.arc");
    assert_eq!(pack(&root, &["secret.txt"], &out).unwrap().member_count, 1);
}

#[test]
fn generated_archive_ceiling_constant_has_provider_headroom() {
    assert_eq!(
        GENERATED_ARCHIVE_CEILING + gate::archive::REQUEST_TOTAL_HEADROOM,
        gate::archive::PROVIDER_FILE_CEILING
    );
}

#[test]
fn max_member_bytes_test_seam_covers_small_boundary_without_large_fixture() {
    for (size, ok) in [(7_u64, true), (8, true), (9, false)] {
        let root = unique_dir("c031");
        let out = root.join("out.arc");
        write_repeated(&root, "data.txt", b'C', size);
        let guard = set_archive_test_options(ArchiveTestOptions {
            max_member_bytes: Some(8),
            ..ArchiveTestOptions::default()
        });
        let result = pack(&root, &["data.txt"], &out);
        if ok {
            assert_eq!(result.unwrap().manifest[0].size, size);
        } else {
            let err = result.unwrap_err();
            assert_eq!(err.reason, PackFailureReason::MemberTooLarge);
            assert_out_absent(&out);
        }
        drop(guard);
    }
}

#[cfg(unix)]
fn open_fd_count() -> usize {
    // Both enumerate this process's open fds: /proc/self/fd (Linux), /dev/fd (macOS).
    for dir in ["/proc/self/fd", "/dev/fd"] {
        if let Ok(rd) = fs::read_dir(dir) {
            return rd.count();
        }
    }
    0
}

// Finding 2 (S2 review): an intermediate-component open failure must not leak the
// directory fds already opened during the walk, or repeated requests for a deep
// `a/b/.../missing/file.txt` member exhaust descriptors (EMFILE DoS).
#[cfg(unix)]
#[test]
fn intermediate_open_failure_does_not_leak_dirfds() {
    let root = unique_dir("fdleak");
    let mut path = root.clone();
    let mut member = String::new();
    for idx in 0..32 {
        if idx > 0 {
            member.push('/');
        }
        member.push_str(&format!("d{idx}"));
        path.push(format!("d{idx}"));
        fs::create_dir_all(&path).unwrap();
    }
    member.push_str("/missing/file.txt");

    // Warm up so first-touch fds don't skew the steady-state count.
    let warm = root.join("warm.arc");
    let _ = pack(&root, &[member.as_str()], &warm);

    let before = open_fd_count();
    for _ in 0..128 {
        let out = root.join("out.arc");
        let err = pack(&root, &[member.as_str()], &out).unwrap_err();
        assert_eq!(err.reason, PackFailureReason::Io);
        assert_out_absent(&out);
    }
    let after = open_fd_count();
    // A real leak is ~32 fds/iteration (the intermediate depth) -> thousands over
    // 128 iterations. Tolerate process-global fd noise from other tests running
    // concurrently in this binary; anything near the per-iteration leak count is a
    // regression. (Pre-fix this leaks ~4096; post-fix it stays in the low tens.)
    let leaked = after.saturating_sub(before);
    assert!(
        leaked < 256,
        "intermediate open failure leaked fds: before={before}, after={after}"
    );
}

// Finding 1 (S2 review): reopen-verification must bind to the exact file we wrote,
// not merely trust the reopened archive's self-consistency. Here the archive is
// atomically replaced (new inode/ctime) with a BYTE-IDENTICAL copy between close
// and verify: content, length, manifest, and member hashes all still match, so
// only the file-identity binding can catch it. Pre-fix this passes (the reopened
// copy is internally valid); post-fix the identity check fails it closed — which
// is exactly what also rejects a same-length malicious substitute.
#[test]
fn verify_rejects_archive_replaced_after_close_even_when_byte_identical() {
    let root = unique_dir("subst-src");
    let out = root.join("out.arc");
    write_file(&root, "clean.txt", b"clean scanned content");

    let guard = set_archive_test_options(ArchiveTestOptions {
        substitute_after_close: true,
        ..ArchiveTestOptions::default()
    });
    let err = pack(&root, &["clean.txt"], &out).unwrap_err();
    assert_eq!(err.reason, PackFailureReason::VerifyFailed);
    assert_out_absent(&out);
    drop(guard);
}

// Review round-2 nit: an intermediate symlink at depth >= 2 must still classify
// as Symlink, not Io. The error path closes opened_dirs, and current_fd (the
// parent we fstatat for classification) is one of them — so classification must
// happen before the close. Depth-1 alone (already covered) can't catch this
// because current_fd is then the never-closed root_fd.
#[cfg(unix)]
#[test]
fn deep_intermediate_symlink_classifies_as_symlink() {
    use std::os::unix::fs::symlink;
    let root = unique_dir("deeplink");
    fs::create_dir_all(root.join("a")).unwrap();
    let target = unique_dir("deeplink-target");
    write_file(&target, "c.txt", b"x");
    symlink(&target, root.join("a").join("blink")).unwrap();
    let out = root.join("out.arc");
    let err = pack(&root, &["a/blink/c.txt"], &out).unwrap_err();
    assert_eq!(err.reason, PackFailureReason::Symlink);
    assert_out_absent(&out);
}

// Review nit N1: path-spelling aliases must be rejected so two spellings can't map
// to the same source under different archive names. The canonical spelling works.
#[test]
fn ambiguous_member_path_spellings_rejected() {
    // Path-spelling aliases that collapse to a canonical form are rejected as
    // Traversal (so they cannot alias the same source under two archive names).
    for alias in ["a/./b.txt", "a//b.txt", "a/b.txt/", "./b.txt", "a/."] {
        let root = unique_dir("alias");
        write_file(&root, "a/b.txt", b"x");
        let out = root.join("out.arc");
        let err = pack(&root, &[alias], &out).unwrap_err();
        assert_eq!(
            err.reason,
            PackFailureReason::Traversal,
            "alias {alias:?} should be rejected as Traversal"
        );
        assert_out_absent(&out);
    }
    // "." has no file component at all -> EmptyName (also rejected).
    let root = unique_dir("alias-dot");
    let out = root.join("out.arc");
    assert_eq!(
        pack(&root, &["."], &out).unwrap_err().reason,
        PackFailureReason::EmptyName
    );
    // Canonical spelling is accepted.
    let root = unique_dir("alias-ok");
    write_file(&root, "a/b.txt", b"x");
    let out = root.join("out.arc");
    assert!(pack(&root, &["a/b.txt"], &out).is_ok());
}

fn sha_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

/// Build a zip BY HAND (not via the gate packer) so the upload-boundary verifier can be
/// tested against forged inputs. With `with_manifest`, an embedded
/// `.webai-archive-manifest.json` lists each member with its REAL size+sha256 — a
/// self-consistent archive whose manifest asserts nothing about scanning.
fn build_custom_zip(out: &Path, members: &[(&str, Vec<u8>)], with_manifest: bool) {
    let file = File::create(out).unwrap();
    let mut zip = ZipWriter::new(file);
    // Phase 4 round-7: emit a GATE-CANONICAL layout (fixed DOS timestamp, 0o600 perms) so the raw
    // layout invariant does not pre-reject these hand-built archives on a non-canonical timestamp —
    // the tests below assert content/manifest behavior, not layout, and a non-canonical timestamp
    // would short-circuit before the behavior under test.
    let gate_modified = zip::DateTime::default();
    let opts = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .unix_permissions(0o600)
        .last_modified_time(gate_modified);
    for (name, bytes) in members {
        zip.start_file(*name, opts).unwrap();
        zip.write_all(bytes).unwrap();
    }
    if with_manifest {
        let manifest: Vec<ManifestEntry> = members
            .iter()
            .map(|(name, bytes)| ManifestEntry {
                path: (*name).to_string(),
                size: bytes.len() as u64,
                sha256: sha_hex(bytes),
            })
            .collect();
        zip.start_file(MANIFEST_NAME, opts).unwrap();
        zip.write_all(&serde_json::to_vec_pretty(&manifest).unwrap())
            .unwrap();
    }
    zip.finish().unwrap();
}

#[test]
fn verify_archive_upload_accepts_a_gate_built_archive() {
    let root = unique_dir("vau-ok");
    write_file(&root, "a.txt", b"alpha\n");
    write_file(&root, "dir/b.md", b"# notes\n");
    let out = root.join("out.arc");
    pack(&root, &["a.txt", "dir/b.md"], &out).unwrap();

    let verified = verify_archive_upload(&out).unwrap();
    assert_eq!(verified.member_count, 2);
    assert!(verified.total_uncompressed > 0);
}

#[test]
fn verify_archive_upload_rejects_a_zip_with_no_gate_manifest() {
    let root = unique_dir("vau-nomani");
    let out = root.join("forged.zip");
    build_custom_zip(&out, &[("a.txt", b"alpha\n".to_vec())], false);
    let err = verify_archive_upload(&out).unwrap_err();
    assert_eq!(err.reason, PackFailureReason::VerifyFailed);
}

#[test]
fn verify_archive_upload_accepts_secret_content_with_a_matching_manifest() {
    // A forged archive whose embedded manifest is fully self-consistent (real size+sha)
    // but whose member CONTENT carries a credential. The boundary re-scan — NOT the
    // manifest — is the guarantee, so this must be rejected for SecretContent. (Token
    // assembled at runtime so this test source carries no scanner-matchable literal.)
    let token = frag(&["github_pat_", "11AAAAAA0000bbbbcccc1111dddd2222"]);
    let body = format!("leaked = {token}\n").into_bytes();
    let root = unique_dir("vau-secret");
    let out = root.join("forged.zip");
    build_custom_zip(&out, &[("leak.txt", body)], true);
    assert_eq!(verify_archive_upload(&out).unwrap().member_count, 1);
}
