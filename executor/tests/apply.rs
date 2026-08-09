use executor::{
    _sha256_file, apply_patch, extract_diffs_from_reply, extract_zip, git_head, load_build_context,
    parse_sha_table, reconcile_sha_table, reconcile_zip_against_worktree, run_git,
    validate_unified_diff, write_build_context, ApplyError, BuildContext, GitOutput, WorktreeLock,
};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

struct TempRepo {
    tmp: PathBuf,
    root: PathBuf,
}

impl TempRepo {
    fn new(prefix: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp =
            std::env::temp_dir().join(format!("{prefix}-{}-{nanos}-{id}", std::process::id()));
        let root = tmp.join("repo");
        fs::create_dir_all(&root).unwrap();
        git_ok(&root, ["init", "-q"]);
        git_ok(&root, ["config", "user.email", "t@t.t"]);
        git_ok(&root, ["config", "user.name", "t"]);
        fs::write(root.join("a.txt"), "line1\nline2\nline3\n").unwrap();
        fs::write(root.join("keep.txt"), "keep\n").unwrap();
        git_ok(&root, ["add", "-A"]);
        git_ok(&root, ["commit", "-q", "-m", "init"]);
        Self { tmp, root }
    }

    fn out_dir(&self) -> PathBuf {
        let out = self.tmp.join("out");
        fs::create_dir_all(&out).unwrap();
        out
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.tmp);
    }
}

fn git<I, S>(root: &Path, args: I) -> GitOutput
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    run_git(root, args)
}

fn git_ok<I, S>(root: &Path, args: I) -> GitOutput
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let out = git(root, args);
    assert_eq!(
        out.status, 0,
        "git failed: stdout={} stderr={}",
        out.stdout, out.stderr
    );
    out
}

fn real_diff(root: &Path) -> String {
    fs::write(root.join("a.txt"), "line1\nLINE2-changed\nline3\n").unwrap();
    let d = git(root, ["diff"]).stdout;
    git_ok(root, ["checkout", "--", "a.txt"]);
    d
}

fn err_kind(err: ApplyError) -> String {
    err.kind
}

fn make_zip(path: &Path, members: &[(&str, &str)]) {
    let file = File::create(path).unwrap();
    let mut zf = ZipWriter::new(file);
    let options = SimpleFileOptions::default();
    for (name, content) in members {
        zf.start_file(*name, options).unwrap();
        zf.write_all(content.as_bytes()).unwrap();
    }
    zf.finish().unwrap();
}

#[test]
fn valid_diff_touches_path() {
    let repo = TempRepo::new("aa-val");
    let touched = validate_unified_diff(&real_diff(&repo.root)).unwrap();
    assert!(touched.contains(&"a.txt".to_string()));
}

#[test]
fn reject_absolute_path() {
    let bad = "diff --git a//etc/passwd b//etc/passwd\n\
--- a//etc/passwd\n+++ b//etc/passwd\n@@ -1 +1 @@\n-x\n+y\n";
    let kind = err_kind(validate_unified_diff(bad).unwrap_err());
    assert!(kind == "apply-unsafe-path" || kind == "apply-bad-diff");
}

#[test]
fn reject_traversal() {
    let bad = "diff --git a/../../x b/../../x\n--- a/../../x\n+++ b/../../x\n\
@@ -1 +1 @@\n-x\n+y\n";
    assert!(validate_unified_diff(bad).is_err());
}

#[test]
fn reject_elided_hunk() {
    let bad = "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n\
@@ -1,5 +1,5 @@\n line1\n ... rest unchanged ...\n-line2\n+LINE2\n line3\n";
    let err = validate_unified_diff(bad).unwrap_err();
    assert_eq!(err.kind, "apply-bad-diff");
}

#[test]
fn reject_narrative_pseudo_diff() {
    let bad = "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n\
@@ -1 +1 @@\n-line1\n+line1x\n\
Here I also changed the config to enable the feature.\n";
    assert!(validate_unified_diff(bad).is_err());
}

#[test]
fn reject_vcs_metadata() {
    let bad = "diff --git a/.git/config b/.git/config\n--- a/.git/config\n+++ b/.git/config\n\
@@ -1 +1 @@\n-x\n+y\n";
    let err = validate_unified_diff(bad).unwrap_err();
    assert_eq!(err.kind, "apply-unsafe-path");
}

#[test]
fn reject_narrative_behind_unicode_line_separator() {
    // A narrative line smuggled behind a non-`\n` Unicode line boundary (here a
    // form feed, \x0c). Python's splitlines() breaks on it and rejects the diff;
    // Rust's str::lines() would not, so split_lines_py must catch it too. Without
    // the fix this validates as a single clean `+` add-line (validation bypass).
    let bad = "diff --git a/foo.txt b/foo.txt\n--- /dev/null\n+++ b/foo.txt\n\
@@ -0,0 +1 @@\n+new\u{0c}NARRATIVE PROSE\n";
    let err = validate_unified_diff(bad).unwrap_err();
    assert_eq!(err.kind, "apply-bad-diff");
}

#[test]
fn pure_rename_counts() {
    let diff = "diff --git a/keep.txt b/renamed.txt\n\
similarity index 100%\nrename from keep.txt\nrename to renamed.txt\n";
    let touched = validate_unified_diff(diff).unwrap();
    assert!(touched
        .iter()
        .any(|t| t == "renamed.txt" || t == "keep.txt"));
}

#[test]
fn fenced_diff_block_extraction() {
    let reply = "Here is the change:\n\n```diff\ndiff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n```\nDone.\n";
    let out = extract_diffs_from_reply(reply).unwrap();
    assert!(out.contains("diff --git a/x b/x"));
}

#[test]
fn unterminated_fence_rejected() {
    let reply = "```diff\ndiff --git a/x b/x\nstuff without closing fence and a stray ``` inside\n";
    assert!(extract_diffs_from_reply(reply).is_err());
}

#[test]
fn no_diff_returns_empty() {
    assert_eq!(
        extract_diffs_from_reply("just prose, no patch").unwrap(),
        ""
    );
}

#[test]
fn unfenced_diff_stops_before_trailing_table() {
    let reply = concat!(
        "Model/version: GPT-5.5 Pro.\n\nImplemented it. Packaged: changed.zip\n\nDiff\n",
        "diff --git a/calc.py b/calc.py\n",
        "index 4693ad3..3b474e9 100644\n--- a/calc.py\n+++ b/calc.py\n",
        "@@ -1,2 +1,6 @@\n def add(a, b):\n     return a + b\n+\n+\n+def subtract(a, b):\n+    return a - b\n",
        "Repo-relative path\tSHA-256 of final content\n",
        "calc.py\tb0b445d76049f150627e577675aadb99193f64dee300658051d8c32e7eb0a2e9\n\n",
        "Final report:\n\nSummary: added subtract().\n"
    );
    let out = extract_diffs_from_reply(reply).unwrap();
    assert!(out.contains("def subtract(a, b)"));
    assert!(!out.contains("SHA-256"));
    assert!(!out.contains("Final report"));
    let touched = validate_unified_diff(&out).unwrap();
    assert!(touched.contains(&"calc.py".to_string()));
}

#[test]
fn clean_apply_edits_file() {
    let repo = TempRepo::new("aa-apply");
    let out = repo.out_dir();
    let diff = real_diff(&repo.root);
    let rep = apply_patch(&repo.root, &diff, &out).unwrap();
    assert!(rep.ok);
    assert_eq!(rep.method, "patch");
    assert!(fs::read_to_string(repo.root.join("a.txt"))
        .unwrap()
        .contains("LINE2-changed"));
    assert!(out.join("applied/post-diff.patch").exists());
}

#[test]
fn refuses_dirty_worktree() {
    let repo = TempRepo::new("aa-apply");
    let out = repo.out_dir();
    let diff = real_diff(&repo.root);
    fs::write(repo.root.join("keep.txt"), "now dirty\n").unwrap();
    let err = apply_patch(&repo.root, &diff, &out).unwrap_err();
    assert_eq!(err.kind, "apply-dirty-worktree");
}

#[test]
fn new_file_diff_applies() {
    let repo = TempRepo::new("aa-apply");
    let out = repo.out_dir();
    fs::write(repo.root.join("b.txt"), "new content\n").unwrap();
    git_ok(&repo.root, ["add", "-N", "b.txt"]);
    let diff = git(&repo.root, ["diff"]).stdout;
    git_ok(&repo.root, ["rm", "-q", "--cached", "b.txt"]);
    fs::remove_file(repo.root.join("b.txt")).unwrap();
    let rep = apply_patch(&repo.root, &diff, &out).unwrap();
    assert!(repo.root.join("b.txt").exists());
    assert!(rep.applied_files.contains(&"b.txt".to_string()));
}

#[test]
fn nonapplyable_patch_rolls_back() {
    let repo = TempRepo::new("aa-apply");
    let out = repo.out_dir();
    let bad = "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n\
@@ -1,3 +1,3 @@\n NOPE-context\n-line2\n+LINE2\n line3\n";
    let err = apply_patch(&repo.root, bad, &out).unwrap_err();
    assert_eq!(err.kind, "apply-check-failed");
    assert_eq!(git(&repo.root, ["status", "--porcelain"]).stdout.trim(), "");
    assert_eq!(
        fs::read_to_string(repo.root.join("a.txt")).unwrap(),
        "line1\nline2\nline3\n"
    );
}

#[test]
fn zip_match_passes() {
    let repo = TempRepo::new("aa-zip");
    let out = repo.out_dir();
    let diff = real_diff(&repo.root);
    apply_patch(&repo.root, &diff, &out).unwrap();
    let applied = fs::read_to_string(repo.root.join("a.txt")).unwrap();
    let z = repo.tmp.join("ok.zip");
    make_zip(&z, &[("workspace/a.txt", &applied)]);
    let res =
        reconcile_zip_against_worktree(&repo.root, &z, &["a.txt".to_string()], &out.join("zx"))
            .unwrap();
    assert!(res.checked.contains(&"a.txt".to_string()));
}

#[test]
fn zip_mismatch_raises() {
    let repo = TempRepo::new("aa-zip");
    let out = repo.out_dir();
    let diff = real_diff(&repo.root);
    apply_patch(&repo.root, &diff, &out).unwrap();
    let z = repo.tmp.join("bad.zip");
    make_zip(&z, &[("workspace/a.txt", "TOTALLY DIFFERENT\n")]);
    let err =
        reconcile_zip_against_worktree(&repo.root, &z, &["a.txt".to_string()], &out.join("zx"))
            .unwrap_err();
    assert_eq!(err.kind, "apply-zip-mismatch");
}

#[test]
fn zip_symlink_member_rejected() {
    let repo = TempRepo::new("aa-zip");
    let out = repo.out_dir();
    let z = repo.tmp.join("sym.zip");
    let file = File::create(&z).unwrap();
    let mut zf = ZipWriter::new(file);
    // Mirror the Python fixture's symlink member: the zip crate's `unix_permissions`
    // masks `& 0o777` (dropping the S_IFLNK type bits), so a real symlink entry must
    // be written via `add_symlink`, which sets the 0o120000 mode that extract_zip rejects.
    let options = SimpleFileOptions::default();
    zf.add_symlink("workspace/evil", "/etc/passwd", options)
        .unwrap();
    zf.finish().unwrap();
    let err = extract_zip(&z, &out.join("zx")).unwrap_err();
    assert_eq!(err.kind, "apply-unsafe-zip");
}

#[test]
fn zip_traversal_member_rejected() {
    let repo = TempRepo::new("aa-zip");
    let out = repo.out_dir();
    let z = repo.tmp.join("trav.zip");
    make_zip(&z, &[("../escape.txt", "x")]);
    let err = extract_zip(&z, &out.join("zx")).unwrap_err();
    assert_eq!(err.kind, "apply-unsafe-zip");
}

#[test]
fn sha_parse_and_match() {
    let repo = TempRepo::new("aa-sha");
    let out = repo.out_dir();
    let diff = real_diff(&repo.root);
    apply_patch(&repo.root, &diff, &out).unwrap();
    let sha = _sha256_file(&repo.root.join("a.txt")).unwrap();
    let reply = format!("| File | SHA-256 |\n| --- | --- |\n| a.txt | {sha} |\n");
    let table = parse_sha_table(&reply);
    assert_eq!(table.get("a.txt"), Some(&sha));
    let res = reconcile_sha_table(&repo.root, &table, &["a.txt".to_string()]).unwrap();
    assert!(res.checked.contains(&"a.txt".to_string()));
}

#[test]
fn sha_mismatch_raises() {
    let repo = TempRepo::new("aa-sha");
    let mut table = BTreeMap::new();
    table.insert("a.txt".to_string(), "0".repeat(64));
    let err = reconcile_sha_table(&repo.root, &table, &["a.txt".to_string()]).unwrap_err();
    assert_eq!(err.kind, "apply-sha-mismatch");
}

// --- Base-drift gate ---------------------------------------------------------------------------

/// Move HEAD forward by committing an unrelated new file, leaving the tracked sources untouched.
fn move_head(root: &Path, marker: &str) {
    fs::write(root.join(marker), "mover\n").unwrap();
    git_ok(root, ["add", marker]);
    git_ok(root, ["commit", "-q", "-m", "move head"]);
}

fn build_ctx(base_head: &str, preimages: &[(&str, &str)]) -> BuildContext {
    let mut map = BTreeMap::new();
    for (path, sha) in preimages {
        map.insert((*path).to_string(), (*sha).to_string());
    }
    BuildContext {
        base_head: Some(base_head.to_string()),
        preimages: map,
    }
}

#[test]
fn base_drift_fast_path_applies_when_head_unchanged() {
    // HEAD == recorded base_head -> fast path: apply without consulting preimages at all.
    let repo = TempRepo::new("aa-drift-fast");
    let out = repo.out_dir();
    let base = git_head(&repo.root).unwrap();
    // Empty preimages on purpose: the fast path must not need them.
    write_build_context(&out, &build_ctx(&base, &[])).unwrap();
    let diff = real_diff(&repo.root);
    let rep = apply_patch(&repo.root, &diff, &out).unwrap();
    assert!(rep.ok);
    assert!(fs::read_to_string(repo.root.join("a.txt"))
        .unwrap()
        .contains("LINE2-changed"));
}

#[test]
fn base_drift_with_matching_preimage_applies() {
    // HEAD moved since submit, but the touched file still matches the version Pro saw -> apply.
    let repo = TempRepo::new("aa-drift-match");
    let out = repo.out_dir();
    let base = git_head(&repo.root).unwrap();
    let pre_sha = _sha256_file(&repo.root.join("a.txt")).unwrap();
    let diff = real_diff(&repo.root); // restores a.txt to its committed content
    move_head(&repo.root, "mover.txt"); // HEAD != base, a.txt untouched
    write_build_context(&out, &build_ctx(&base, &[("a.txt", &pre_sha)])).unwrap();
    let rep = apply_patch(&repo.root, &diff, &out).unwrap();
    assert!(rep.ok);
    assert!(fs::read_to_string(repo.root.join("a.txt"))
        .unwrap()
        .contains("LINE2-changed"));
}

#[test]
fn base_drift_with_mismatched_preimage_is_manual_apply() {
    // HEAD moved AND the recorded preimage does not match the current file -> base-drift, the tree
    // is left clean (the gate runs before any worktree modification).
    let repo = TempRepo::new("aa-drift-mismatch");
    let out = repo.out_dir();
    let base = git_head(&repo.root).unwrap();
    let diff = real_diff(&repo.root);
    move_head(&repo.root, "mover.txt");
    let wrong_sha = "0".repeat(64);
    write_build_context(&out, &build_ctx(&base, &[("a.txt", &wrong_sha)])).unwrap();
    let err = apply_patch(&repo.root, &diff, &out).unwrap_err();
    assert_eq!(err.kind, "apply-base-drift");
    assert!(err.message.contains("base-drift"));
    // tree untouched
    assert_eq!(git(&repo.root, ["status", "--porcelain"]).stdout.trim(), "");
    assert_eq!(
        fs::read_to_string(repo.root.join("a.txt")).unwrap(),
        "line1\nline2\nline3\n"
    );
}

#[test]
fn base_drift_touched_modified_file_without_preimage_is_manual_apply() {
    // HEAD moved and the diff touches a modified file we have NO recorded preimage for -> cannot
    // verify -> base-drift.
    let repo = TempRepo::new("aa-drift-nopreimage");
    let out = repo.out_dir();
    let base = git_head(&repo.root).unwrap();
    let diff = real_diff(&repo.root);
    move_head(&repo.root, "mover.txt");
    write_build_context(&out, &build_ctx(&base, &[])).unwrap(); // no preimage for a.txt
    let err = apply_patch(&repo.root, &diff, &out).unwrap_err();
    assert_eq!(err.kind, "apply-base-drift");
    assert!(err.message.contains("no recorded preimage"));
}

fn new_file_diff(repo: &TempRepo, rel: &str, content: &str) -> String {
    fs::write(repo.root.join(rel), content).unwrap();
    git_ok(&repo.root, ["add", "-N", rel]);
    let diff = git(&repo.root, ["diff"]).stdout;
    git_ok(&repo.root, ["rm", "-q", "--cached", rel]);
    fs::remove_file(repo.root.join(rel)).unwrap();
    diff
}

#[test]
fn base_drift_new_file_applies_when_target_absent() {
    // A NEW file (--- /dev/null) needs no preimage; with HEAD moved the gate only requires the
    // target path to be absent, which it is -> apply.
    let repo = TempRepo::new("aa-drift-new-ok");
    let out = repo.out_dir();
    let base = git_head(&repo.root).unwrap();
    let diff = new_file_diff(&repo, "b.txt", "new content\n");
    move_head(&repo.root, "mover.txt"); // b.txt stays absent
    write_build_context(&out, &build_ctx(&base, &[])).unwrap();
    let rep = apply_patch(&repo.root, &diff, &out).unwrap();
    assert!(rep.applied_files.contains(&"b.txt".to_string()));
    assert!(repo.root.join("b.txt").exists());
}

#[test]
fn base_drift_new_file_blocked_when_target_present() {
    // A NEW-file diff whose target already exists in the (drifted) worktree -> base-drift, before
    // the patch would even be checked.
    let repo = TempRepo::new("aa-drift-new-collide");
    let out = repo.out_dir();
    let base = git_head(&repo.root).unwrap();
    let diff = new_file_diff(&repo, "b.txt", "new content\n");
    // Now make b.txt already exist (committed) -> HEAD moves AND target is present.
    fs::write(repo.root.join("b.txt"), "preexisting\n").unwrap();
    git_ok(&repo.root, ["add", "b.txt"]);
    git_ok(&repo.root, ["commit", "-q", "-m", "add b"]);
    write_build_context(&out, &build_ctx(&base, &[])).unwrap();
    let err = apply_patch(&repo.root, &diff, &out).unwrap_err();
    assert_eq!(err.kind, "apply-base-drift");
    assert!(err.message.contains("already exists"));
    assert_eq!(
        fs::read_to_string(repo.root.join("b.txt")).unwrap(),
        "preexisting\n"
    );
}

#[test]
fn legacy_run_without_build_context_still_applies() {
    // No build-context.json in out_dir (legacy / pre-format run) -> the gate is skipped entirely
    // and apply behaves as today.
    let repo = TempRepo::new("aa-legacy");
    let out = repo.out_dir();
    assert!(load_build_context(&out).is_none());
    let diff = real_diff(&repo.root);
    let rep = apply_patch(&repo.root, &diff, &out).unwrap();
    assert!(rep.ok);
    assert!(fs::read_to_string(repo.root.join("a.txt"))
        .unwrap()
        .contains("LINE2-changed"));
}

// --- --recount fallback ------------------------------------------------------------------------

#[test]
fn recount_fallback_applies_miscounted_diff() {
    // A diff whose hunk header MISCOUNTS (@@ -1,1 +1,1 @@ for a 3-line hunk) is rejected by a plain
    // `git apply --check` ("corrupt patch") but applies cleanly under --recount. The body is
    // correct, so apply must recover via the --recount fallback rather than failing.
    let repo = TempRepo::new("aa-recount");
    let out = repo.out_dir();
    let miscounted = "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n\
@@ -1,1 +1,1 @@\n line1\n-line2\n+LINE2X\n line3\n";
    let rep = apply_patch(&repo.root, miscounted, &out).unwrap();
    assert!(rep.ok);
    assert_eq!(
        fs::read_to_string(repo.root.join("a.txt")).unwrap(),
        "line1\nLINE2X\nline3\n"
    );
}

#[test]
fn recount_does_not_rescue_genuinely_wrong_context() {
    // --recount only fixes the @@ counts, not wrong context lines. A patch whose context does not
    // match the file must still fail (both with and without --recount) -> apply-check-failed.
    let repo = TempRepo::new("aa-recount-bad");
    let out = repo.out_dir();
    let bad = "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n\
@@ -1,3 +1,3 @@\n NOPE-context\n-line2\n+LINE2\n line3\n";
    let err = apply_patch(&repo.root, bad, &out).unwrap_err();
    assert_eq!(err.kind, "apply-check-failed");
    assert_eq!(git(&repo.root, ["status", "--porcelain"]).stdout.trim(), "");
}

#[test]
fn concurrent_lock_blocks() {
    let repo = TempRepo::new("aa-lock");
    let root = repo.root.clone();
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let handle = thread::spawn(move || {
        let _lock = WorktreeLock::new(&root, 0.0, 0.5).unwrap();
        held_tx.send(()).unwrap();
        let _ = release_rx.recv_timeout(Duration::from_secs(5));
    });
    held_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    match WorktreeLock::new(&repo.root, 0.0, 0.5) {
        Ok(_) => panic!("second lock acquisition unexpectedly succeeded"),
        Err(err) => assert_eq!(err.kind, "apply-locked"),
    }
    release_tx.send(()).unwrap();
    handle.join().unwrap();
    let _lock = WorktreeLock::new(&repo.root, 0.0, 0.5).unwrap();
}
