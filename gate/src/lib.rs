//! Shared pure-logic security gates for `webai-dispatch`.
//!
//! This crate intentionally contains no browser, network, async, or provider code. It is linked by the
//! Rust daemon and exposed through the `webai-gate` JSON CLI so security-sensitive decisions have one
//! implementation.

pub mod archive;
pub mod audit;
pub mod auth;
pub mod cookie;
pub mod disclosure;
pub mod download;
pub mod lease;
pub mod model_trust;
pub mod pathjail;
pub mod secret;
pub mod upload;

pub use archive::{
    pack_archive, pack_archive_with_content_policy, verify_archive_upload,
    verify_archive_upload_with_content_policy, ArchiveContentPolicy, ManifestEntry, PackError,
    PackFailureReason, PackRequest, PackResult, VerifiedUpload, PROVIDER_FILE_CEILING,
};
pub use audit::sanitize_field;
pub use auth::{wire, OperatorCredential, ServiceCredential};
pub use cookie::{cookie_deletable, cookie_delete_tier, cookie_protected};
pub use disclosure::{
    render_disclosure, DisclosureEntry, DisclosureManifest, DisclosureOverrides, UploadedArtifact,
};
pub use download::{
    chatgpt_interpreter_download_reject_reason, classify_download_verification,
    is_chatgpt_interpreter_download_url, manifest_entry_by_name, parse_download_manifest,
    safe_download_basename, DownloadManifestEntry, DownloadVerification,
};
pub use lease::{
    check_intent_matches, mint_lease, verify_lease_token, CapabilityClaims, ConsumedLeases, Intent,
    Lease, LeaseClaims, LeaseError, LeaseRequest, LeaseTransition, LeaseVerifier, OverviewPhase,
    ParsedIntent, TaskCapability, TestLeaseIssuer, VerifiedLease,
};
pub use model_trust::{
    classify_answer_trust, classify_answer_trust_params, classify_answer_trust_with,
    classify_self_report, model_self_report_ok, reasoning_duration_seconds, SelfReport,
    TrustParams, TrustVerdict, DEFAULT_MIN_ANSWER_CHARS,
};
pub use pathjail::{path_within_roots, JailError};
pub use secret::{
    decoded_basic_auth_spans, normalized_parts, redact_text, scan_text_for_secrets,
    secret_name_hit, SecretHit, StreamOutcome, StreamScanConfig, StreamScanResult,
    StreamingSecretScanner, SECRET_BLOCKING_ENABLED,
};
pub use upload::{
    check_path_not_secret, sha256_file, unique_upload_name, validate_upload_source,
    validate_upload_source_ext, UploadError, MAX_UPLOAD_FILE_BYTES,
};
