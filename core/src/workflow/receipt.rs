//! S4 versioned receipt-chain value types + deterministic content hashing.
//!
//! ## D8 honesty (HARD constraint — must never be softened in any doc/API/error)
//! Under the shipped option-0 (same-uid) trust domain these receipts form a
//! **daemon-authored cooperative audit trail**, NOT a tamper-proof / non-repudiable
//! / unforgeable record. A process running as the same uid can read the signing key
//! and fabricate or delete receipts and logs. Nothing in this module — type name,
//! field, doc, or error — claims cryptographic enforcement, tamper-proof audit, or
//! unforgeable approval against a malicious same-uid agent. The per-entry
//! `prev_hash`/`seq` chain (see [`LogEntry`]) lets a verifier detect *interior*
//! omission, reordering, or accidental corruption within the honest-daemon model. It
//! does NOT detect suffix truncation (deletion of the final entries) on its own —
//! that requires an externally-anchored tip — and it does not prevent same-uid
//! tampering at all (an attacker who can delete a log line can also rewrite the chain
//! and any anchor that lives in the same domain). True non-mintability / tamper
//! evidence is a separate, deferred trust domain (see
//! `.webai/designs/s4-issuer-trust-domain.md`).

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Receipt/log schema version. Bumped on any wire-incompatible field change so a
/// verifier fails closed on an unknown version rather than silently mis-reading an
/// older/newer layout (S4 design delta 13).
pub const SCHEMA_VERSION: u32 = 1;

/// Genesis `prev_hash` for the first append-only log entry (64 hex zeros).
pub const GENESIS_PREV_HASH: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";

/// The authorization tuple (S4 design delta 2). plan-review, preexec-overview, and
/// human-approval receipts ALL bind this exact tuple. Any change to `plan_revision`
/// or `baseline_commit`, or a new `approval_epoch` from a remediation (delta 12),
/// invalidates the prior authorization set — old receipts become evidence, not
/// authorization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorizationTuple {
    pub workflow_id: String,
    pub plan_revision: String,
    pub baseline_commit: String,
    pub approval_epoch: u64,
}

/// Receipt kinds. The two pre-exec gates, the persisted human approval, the stage
/// chain (authoritative vs evidence-only attempt, delta 5), and the two overview
/// hard gates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptKind {
    PlanReview,
    PreexecOverview,
    /// Persisted human approval (delta 3: keyed by workflow_id + baseline_commit +
    /// approval_epoch, NOT just plan_revision).
    HumanApproval,
    /// Authoritative, chain-advancing stage receipt — created ONLY by a passing review.
    Stage,
    /// Evidence-only failed implementation/review attempt (delta 5). Does NOT advance
    /// the chain; the workflow stays in `STAGE_n`.
    StageAttempt,
    PostexecOverview,
    FinalOverview,
}

impl ReceiptKind {
    /// Stable lowercase token used in create-once receipt filenames.
    pub fn token(self) -> &'static str {
        match self {
            ReceiptKind::PlanReview => "plan-review",
            ReceiptKind::PreexecOverview => "preexec-overview",
            ReceiptKind::HumanApproval => "human-approval",
            ReceiptKind::Stage => "stage",
            ReceiptKind::StageAttempt => "stage-attempt",
            ReceiptKind::PostexecOverview => "postexec-overview",
            ReceiptKind::FinalOverview => "final-overview",
        }
    }
}

/// A review/overview outcome. FIX-FIRST stays in the same stage (delta 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Ship,
    FixFirst,
}

/// One receipt. Fields are always serialized (no `skip_serializing_if`) so the
/// canonical byte form is stable for [`content_hash`]. The hash is computed OVER the
/// receipt and stored OUT OF BAND (log entry / return value), never inside the
/// receipt, to avoid a self-referential field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub schema_version: u32,
    pub kind: ReceiptKind,
    pub tuple: AuthorizationTuple,
    /// 1-based stage index for `Stage` / `StageAttempt`; `None` otherwise.
    pub stage_id: Option<u32>,
    /// 1-based attempt index for `StageAttempt`; `None` otherwise.
    pub attempt_id: Option<u32>,
    /// For stage receipts: `expected_parent` = approved baseline (stage 1, delta 4)
    /// or the previous passing stage's `result_commit` (stage n>1).
    pub parent_commit: Option<String>,
    pub result_commit: Option<String>,
    pub impl_task_id: Option<String>,
    pub review_task_id: Option<String>,
    pub verdict: Option<Verdict>,
    pub created_at: u64,
    /// Provenance string (e.g. "exit-plan-mode", "dispatch-adapter"). Cooperative
    /// only — same-uid forgeable (D8).
    pub source: String,
}

impl Receipt {
    /// The create-once filename component for this receipt's identity (delta 3).
    /// create-once tuple receipts are keyed by `{token}-{workflow}-{epoch}-{baseline}`;
    /// stage receipts add the stage id; attempts add the attempt id. The caller MUST
    /// have validated every interpolated component with [`is_safe_path_component`].
    pub fn file_stem(&self) -> String {
        let t = &self.tuple;
        match self.kind {
            ReceiptKind::Stage => format!(
                "{}-{}-{}-s{}",
                self.kind.token(),
                t.workflow_id,
                t.approval_epoch,
                self.stage_id.unwrap_or(0)
            ),
            ReceiptKind::StageAttempt => format!(
                "{}-{}-{}-s{}-a{}",
                self.kind.token(),
                t.workflow_id,
                t.approval_epoch,
                self.stage_id.unwrap_or(0),
                self.attempt_id.unwrap_or(0)
            ),
            _ => tuple_receipt_stem(self.kind, t),
        }
    }
}

/// The create-once stem for a tuple-keyed (non-stage) receipt: plan-review,
/// preexec-overview, human-approval, postexec-overview, final-overview. Keyed by
/// workflow_id + approval_epoch + baseline_commit (delta 3). Stage / StageAttempt
/// receipts are keyed differently — use [`Receipt::file_stem`].
pub fn tuple_receipt_stem(kind: ReceiptKind, tuple: &AuthorizationTuple) -> String {
    format!(
        "{}-{}-{}-{}",
        kind.token(),
        tuple.workflow_id,
        tuple.approval_epoch,
        tuple.baseline_commit
    )
}

/// One append-only log entry. `prev_hash` links to the previous entry's
/// [`content_hash`], `seq` is contiguous from 0; together they let a verifier detect
/// interior omission/reordering/corruption (delta 11) within the honest-daemon model.
/// They do NOT detect suffix truncation without an externally-anchored tip (option-0
/// limitation — see the module docs).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntry {
    pub seq: u64,
    pub prev_hash: String,
    pub ts: u64,
    pub event: String,
    /// Bounded structured detail. serde_json's default `Map` is sorted (no
    /// `preserve_order` feature), so this serializes deterministically.
    pub detail: serde_json::Value,
}

/// Deterministic canonical bytes for any receipt/log value. serde structs serialize
/// in declaration order and `serde_json::Value` objects serialize with sorted keys
/// (default feature set), so this is stable for a fixed `schema_version`.
pub fn canonical_bytes<T: Serialize>(value: &T) -> Result<Vec<u8>, serde_json::Error> {
    serde_json::to_vec(value)
}

/// Hex SHA-256 of a value's canonical bytes.
pub fn content_hash<T: Serialize>(value: &T) -> Result<String, serde_json::Error> {
    Ok(hex_sha256(&canonical_bytes(value)?))
}

/// Hex SHA-256 of a byte slice.
pub fn hex_sha256(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_encode(&hasher.finalize())
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(char::from(HEX[usize::from(b >> 4)]));
        out.push(char::from(HEX[usize::from(b & 0x0f)]));
    }
    out
}

/// Whether `s` is safe to interpolate into a receipt/jti FILENAME: non-empty, not a
/// path-spelling alias (`.`/`..`), bounded length, and only `[A-Za-z0-9._-]`. This
/// is the fail-closed gate that keeps a hostile `workflow_id`/commit/jti from
/// escaping the receipts directory via the filename (a same-uid actor can still write
/// the directory directly — that is the documented option-0 limitation, D8).
pub fn is_safe_path_component(s: &str) -> bool {
    if s.is_empty() || s.len() > 256 || s == "." || s == ".." {
        return false;
    }
    s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tuple() -> AuthorizationTuple {
        AuthorizationTuple {
            workflow_id: "wf1".to_string(),
            plan_revision: "plan-abc".to_string(),
            baseline_commit: "deadbeef".to_string(),
            approval_epoch: 0,
        }
    }

    fn stage_receipt() -> Receipt {
        Receipt {
            schema_version: SCHEMA_VERSION,
            kind: ReceiptKind::Stage,
            tuple: tuple(),
            stage_id: Some(2),
            attempt_id: None,
            parent_commit: Some("p".to_string()),
            result_commit: Some("r".to_string()),
            impl_task_id: Some("task-i".to_string()),
            review_task_id: Some("task-r".to_string()),
            verdict: Some(Verdict::Ship),
            created_at: 1_700_000_000,
            source: "test".to_string(),
        }
    }

    #[test]
    fn content_hash_is_deterministic_and_order_stable() {
        let r = stage_receipt();
        assert_eq!(content_hash(&r).unwrap(), content_hash(&r.clone()).unwrap());
        // 64 hex chars.
        assert_eq!(content_hash(&r).unwrap().len(), 64);
    }

    #[test]
    fn content_hash_changes_when_any_field_changes() {
        let a = stage_receipt();
        let mut b = stage_receipt();
        b.result_commit = Some("different".to_string());
        assert_ne!(content_hash(&a).unwrap(), content_hash(&b).unwrap());
    }

    #[test]
    fn log_entry_detail_object_serializes_with_sorted_keys() {
        // Two Values built in different insertion orders hash identically (sorted keys).
        let v1 = serde_json::json!({ "b": 2, "a": 1 });
        let v2 = serde_json::json!({ "a": 1, "b": 2 });
        assert_eq!(content_hash(&v1).unwrap(), content_hash(&v2).unwrap());
    }

    #[test]
    fn create_once_filenames_distinguish_identity() {
        // Stage vs attempt vs tuple receipts produce distinct, identity-bearing stems.
        let stage = stage_receipt();
        assert_eq!(stage.file_stem(), "stage-wf1-0-s2");

        let mut attempt = stage_receipt();
        attempt.kind = ReceiptKind::StageAttempt;
        attempt.attempt_id = Some(3);
        assert_eq!(attempt.file_stem(), "stage-attempt-wf1-0-s2-a3");

        let mut approval = stage_receipt();
        approval.kind = ReceiptKind::HumanApproval;
        // delta 3: keyed by workflow + epoch + baseline (not plan_revision/stage).
        assert_eq!(approval.file_stem(), "human-approval-wf1-0-deadbeef");
    }

    #[test]
    fn human_approval_key_differs_by_baseline_not_just_plan() {
        // delta 3: same plan text against a different baseline must NOT collide.
        let mut a = stage_receipt();
        a.kind = ReceiptKind::HumanApproval;
        let mut b = a.clone();
        b.tuple.baseline_commit = "other".to_string();
        assert_ne!(a.file_stem(), b.file_stem());
    }

    #[test]
    fn remediation_epoch_changes_the_create_once_key() {
        // delta 12: a new approval_epoch must not reuse the prior approval's key.
        let mut a = stage_receipt();
        a.kind = ReceiptKind::HumanApproval;
        let mut b = a.clone();
        b.tuple.approval_epoch = 1;
        assert_ne!(a.file_stem(), b.file_stem());
    }

    #[test]
    fn safe_path_component_rejects_traversal_and_separators() {
        assert!(is_safe_path_component("abc123"));
        assert!(is_safe_path_component("plan-r1.2_x"));
        assert!(!is_safe_path_component(""));
        assert!(!is_safe_path_component("."));
        assert!(!is_safe_path_component(".."));
        assert!(!is_safe_path_component("a/b"));
        assert!(!is_safe_path_component("a\\b"));
        assert!(!is_safe_path_component("a b"));
        assert!(!is_safe_path_component("a\nb"));
        assert!(!is_safe_path_component(&"x".repeat(257)));
    }
}
