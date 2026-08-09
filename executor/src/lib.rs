pub mod apply;
pub mod ask;
pub mod attach;
pub mod brief;
pub mod creds;
pub mod daemon;
pub mod disclosure;
pub mod home;
pub mod http;
pub mod implement;
pub mod inspect;
pub mod install;
pub mod native_host;
pub mod research;

pub use apply::{
    _owned_subdir, _sha256_file, apply_patch, base_drift_gate, extract_diffs_from_reply,
    extract_zip, git_head, git_no_index_file_diff, git_path_tracked, git_root, load_build_context,
    member_rel, owned_subdir, parse_sha_table, reconcile_sha_table, reconcile_zip_against_worktree,
    require_clean_worktree, rollback_to_clean, run_git, sha256_file, validate_unified_diff,
    write_build_context, ApplyError, ApplyReport, BuildContext, ExtractedZipEntry, GitOutput,
    ShaReconcileReport, WorktreeLock, ZipReconcileReport,
};

pub use attach::{
    collect_attachments, collect_handoff_attachments, looks_binary, scan_prompt_for_secrets,
    PromptSecretScan, MAX_ATTACH_BYTES,
};
pub use brief::{
    build_ask_brief, build_brief, build_gdrive_prefetch_brief, build_github_brief,
    build_github_gdrive_handoff_brief, build_github_gdrive_push_brief, build_github_prefetch_brief,
    build_review_brief, BRIEF_TEMPLATE,
};
pub use daemon::{
    coldstart_and_wait, submit_with_coldstart, ColdstartBudget, DaemonControl, LaunchdControl,
    ReadyProbe, DAEMON_LABEL,
};
pub use disclosure::write_disclosure;
pub use http::{
    cancel, config_port, health_check, is_connection_refused, poll_result, readyz,
    resolve_base_url, resolve_base_url_with_config, submit, submit_with_options, HelperError,
    SubmitOptions,
};
pub use install::atomic_install;
