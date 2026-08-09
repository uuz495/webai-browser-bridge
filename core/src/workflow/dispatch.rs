//! S4 dispatch structured-receipt schema + strict fail-closed verifier (delta 13).
//!
//! A dispatch adapter (Claude Code Workflow / Agent, Codex subagent, or inline)
//! reports a job back to the main verifier as a [`DispatchReceipt`]. Validation
//! results are **wrapper-captured** (argv / cwd / exit code / output hash), NOT a
//! free-form model claim like "tests passed". [`verify_dispatch_receipt`] checks the
//! receipt against the daemon's authoritative [`ExpectedDispatch`] and **fails closed**
//! on any missing field, schema mismatch, identity mismatch, non-monotonic
//! stage/attempt, oversized summary/output, or — for a SHIP verdict — a missing result
//! commit, a dirty tree, or any required validation that did not pass.
//!
//! ## D8 honesty (HARD constraint)
//! A same-uid adapter can fabricate exit codes and hashes; this schema raises the bar
//! and gives the honest main verifier independently-checkable structure, but it is not
//! tamper-proof against a malicious same-uid process. The stronger option (the daemon
//! re-running the validation commands itself) is noted in the design and left for a
//! follow-up; nothing here claims the model's reported exit codes are trustworthy
//! against a hostile adapter.

use super::receipt::Verdict;
use serde::{Deserialize, Serialize};

/// Dispatch-receipt schema version (independent of the receipt-chain version).
pub const DISPATCH_SCHEMA_VERSION: u32 = 1;

/// Bounds (delta 13: bounded sizes). A receipt exceeding any of these is rejected.
pub const MAX_SUMMARY_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_VALIDATION_OUTPUT_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_VALIDATIONS: usize = 64;
pub const MAX_ARGV_LEN: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchTransition {
    Implement,
    Review,
    Overview,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchOverviewPhase {
    PreExec,
    PostExec,
}

/// One wrapper-captured validation command execution (delta 13). The `output_sha256`
/// and `output_bytes` fields let the main verifier reference the captured output
/// without trusting a prose summary; `label` names a required check (e.g. "cargo-test").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationRecord {
    pub label: String,
    pub argv: Vec<String>,
    pub cwd: String,
    pub exit_code: i32,
    pub timed_out: bool,
    pub output_sha256: String,
    pub output_bytes: u64,
    /// F5.3: the timeout limit (seconds) the wrapper enforced, if any.
    pub timeout_secs: Option<u64>,
    /// F5.3: an identifier/hash of the environment policy the command ran under (e.g.
    /// "daemon-fixed"), so the receipt records HOW the command ran, not just that it ran.
    pub env_policy: String,
}

impl ValidationRecord {
    fn passed(&self) -> bool {
        self.exit_code == 0 && !self.timed_out
    }
}

/// A required validation as the daemon expects it (F5.1 + R2-5): the FULL command
/// identity that must have run and passed — not just a label/argv, but the cwd, the
/// environment policy, and the timeout policy, so a matching label running the same
/// argv in a different cwd / under a different env can't satisfy it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequiredValidation {
    pub label: String,
    pub argv: Vec<String>,
    pub cwd: String,
    pub env_policy: String,
    pub timeout_secs: Option<u64>,
}

/// The sub→main dispatch receipt. Always-serialized fields (no `skip_serializing_if`)
/// so a missing field on the wire is a parse error, not a silent default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchReceipt {
    pub schema_version: u32,
    pub workflow_id: String,
    pub adapter_kind: String,
    pub adapter_version: String,
    pub transition: DispatchTransition,
    pub overview_phase: Option<DispatchOverviewPhase>,
    pub stage_id: Option<u32>,
    pub attempt_id: Option<u32>,
    pub task_id: String,
    pub plan_revision: String,
    pub baseline_commit: String,
    pub expected_parent: String,
    pub actual_result_commit: Option<String>,
    pub verdict: Verdict,
    pub validations: Vec<ValidationRecord>,
    pub worktree_clean: bool,
    pub summary_path: String,
    pub summary_sha256: String,
    pub summary_bytes: u64,
}

/// The daemon's authoritative expectations for a dispatch, derived from the workflow
/// state + the lease (never from the receipt itself).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedDispatch {
    pub workflow_id: String,
    pub transition: DispatchTransition,
    pub overview_phase: Option<DispatchOverviewPhase>,
    pub stage_id: Option<u32>,
    pub attempt_id: Option<u32>,
    pub task_id: String,
    pub plan_revision: String,
    pub baseline_commit: String,
    pub expected_parent: String,
    /// F5.2: the result commit the implementation is EXPECTED to have produced. Per the
    /// struct doc above it is derived from the workflow state + the lease, i.e. the
    /// lease-bound COOPERATIVE CLAIM under D8 — NOT a daemon-observed git HEAD (the daemon
    /// cannot observe the caller's worktree). A SHIP implement receipt's
    /// `actual_result_commit` must CROSS-CHECK equal to this exactly (when known); that
    /// rejects an internally inconsistent receipt, it is not independent verification of
    /// the caller's git state.
    pub expected_result_commit: Option<String>,
    /// F5.1: the validations that MUST be present and passing for a SHIP verdict, by
    /// exact command identity (label + argv), not just a label.
    pub required_validations: Vec<RequiredValidation>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum DispatchError {
    #[error("dispatch schema version {0} is not the supported {DISPATCH_SCHEMA_VERSION}")]
    UnsupportedSchema(u32),
    #[error("dispatch field {field} mismatch")]
    FieldMismatch { field: &'static str },
    #[error("dispatch summary is invalid: {0}")]
    InvalidSummary(String),
    #[error("dispatch validation record is invalid: {0}")]
    InvalidValidation(String),
    #[error("too many validation records ({0} > {MAX_VALIDATIONS})")]
    TooManyValidations(usize),
    #[error("a SHIP verdict is missing the result commit")]
    MissingResultCommit,
    #[error("the reported result commit does not match the expected (lease-bound) result commit")]
    ResultCommitMismatch,
    #[error("a SHIP verdict reported a dirty worktree")]
    DirtyWorktree,
    #[error("required validation {0:?} is missing or did not pass")]
    RequiredValidationFailed(String),
}

/// Strictly verify a dispatch receipt against the daemon's expectations. Fails closed
/// on the first discrepancy (delta 13). A SHIP verdict additionally requires a result
/// commit (for an implement), a clean worktree, and every required validation passing;
/// a FIX-FIRST verdict need only be structurally valid + identity-bound.
pub fn verify_dispatch_receipt(
    receipt: &DispatchReceipt,
    expected: &ExpectedDispatch,
) -> Result<(), DispatchError> {
    if receipt.schema_version != DISPATCH_SCHEMA_VERSION {
        return Err(DispatchError::UnsupportedSchema(receipt.schema_version));
    }

    // --- identity binding (fail closed on any mismatch) ---
    check(receipt.workflow_id == expected.workflow_id, "workflow_id")?;
    check(receipt.transition == expected.transition, "transition")?;
    check(
        receipt.overview_phase == expected.overview_phase,
        "overview_phase",
    )?;
    check(receipt.stage_id == expected.stage_id, "stage_id")?;
    check(receipt.attempt_id == expected.attempt_id, "attempt_id")?;
    check(receipt.task_id == expected.task_id, "task_id")?;
    check(
        receipt.plan_revision == expected.plan_revision,
        "plan_revision",
    )?;
    check(
        receipt.baseline_commit == expected.baseline_commit,
        "baseline_commit",
    )?;
    check(
        receipt.expected_parent == expected.expected_parent,
        "expected_parent",
    )?;

    // --- bounded, well-formed summary ---
    if receipt.summary_path.is_empty() {
        return Err(DispatchError::InvalidSummary(
            "empty summary_path".to_string(),
        ));
    }
    if receipt.summary_bytes > MAX_SUMMARY_BYTES {
        return Err(DispatchError::InvalidSummary(
            "summary too large".to_string(),
        ));
    }
    if !is_sha256_hex(&receipt.summary_sha256) {
        return Err(DispatchError::InvalidSummary(
            "summary_sha256 is not 64 hex chars".to_string(),
        ));
    }

    // --- bounded, well-formed validation records ---
    if receipt.validations.len() > MAX_VALIDATIONS {
        return Err(DispatchError::TooManyValidations(receipt.validations.len()));
    }
    for v in &receipt.validations {
        if v.argv.is_empty() || v.argv.len() > MAX_ARGV_LEN {
            return Err(DispatchError::InvalidValidation(format!(
                "validation {:?} has an empty or oversized argv",
                v.label
            )));
        }
        if v.output_bytes > MAX_VALIDATION_OUTPUT_BYTES {
            return Err(DispatchError::InvalidValidation(format!(
                "validation {:?} output too large",
                v.label
            )));
        }
        if !is_sha256_hex(&v.output_sha256) {
            return Err(DispatchError::InvalidValidation(format!(
                "validation {:?} output_sha256 is not 64 hex chars",
                v.label
            )));
        }
    }

    // --- verdict-specific gates ---
    if receipt.verdict == Verdict::Ship {
        if receipt.transition == DispatchTransition::Implement {
            let actual = receipt.actual_result_commit.as_deref().unwrap_or("");
            if actual.is_empty() {
                return Err(DispatchError::MissingResultCommit);
            }
            // R2-6 (D8 cooperative claim): a SHIP implement MUST have an expected result
            // commit (the lease-bound cooperative claim carried in the workflow state — NOT
            // a daemon-observed git HEAD; the daemon cannot observe the caller's worktree),
            // and the receipt's claimed result must CROSS-CHECK equal to it exactly — fail
            // closed if it is unset (no claim to cross-check against) or mismatched, never
            // accept an arbitrary commit.
            match &expected.expected_result_commit {
                None => return Err(DispatchError::ResultCommitMismatch),
                Some(expected_commit) if actual != expected_commit => {
                    return Err(DispatchError::ResultCommitMismatch);
                }
                Some(_) => {}
            }
        }
        if !receipt.worktree_clean {
            return Err(DispatchError::DirtyWorktree);
        }
        // F5.1 + R2-5: each required validation must be present with the EXACT command
        // identity — label, argv, cwd, env policy, AND timeout policy — and have passed.
        // A matching label running `true`, or in a different cwd / under a different env,
        // is rejected.
        for req in &expected.required_validations {
            let ok = receipt.validations.iter().any(|v| {
                v.label == req.label
                    && v.argv == req.argv
                    && v.cwd == req.cwd
                    && v.env_policy == req.env_policy
                    && v.timeout_secs == req.timeout_secs
                    && v.passed()
            });
            if !ok {
                return Err(DispatchError::RequiredValidationFailed(req.label.clone()));
            }
        }
    }

    Ok(())
}

fn check(condition: bool, field: &'static str) -> Result<(), DispatchError> {
    if condition {
        Ok(())
    } else {
        Err(DispatchError::FieldMismatch { field })
    }
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex64(c: char) -> String {
        c.to_string().repeat(64)
    }

    fn test_argv() -> Vec<String> {
        vec!["cargo".into(), "test".into(), "--workspace".into()]
    }
    fn clippy_argv() -> Vec<String> {
        vec!["cargo".into(), "clippy".into()]
    }

    fn required(label: &str, argv: Vec<String>) -> RequiredValidation {
        RequiredValidation {
            label: label.to_string(),
            argv,
            cwd: "/repo".to_string(),
            env_policy: "daemon-fixed".to_string(),
            timeout_secs: Some(600),
        }
    }

    fn expected() -> ExpectedDispatch {
        ExpectedDispatch {
            workflow_id: "wf1".to_string(),
            transition: DispatchTransition::Implement,
            overview_phase: None,
            stage_id: Some(1),
            attempt_id: Some(1),
            task_id: "task-i".to_string(),
            plan_revision: "plan-r1".to_string(),
            baseline_commit: "base0".to_string(),
            expected_parent: "base0".to_string(),
            expected_result_commit: Some("c1".to_string()),
            required_validations: vec![
                required("cargo-test", test_argv()),
                required("cargo-clippy", clippy_argv()),
            ],
        }
    }

    fn passing_validation(label: &str, argv: Vec<String>) -> ValidationRecord {
        ValidationRecord {
            label: label.to_string(),
            argv,
            cwd: "/repo".to_string(),
            exit_code: 0,
            timed_out: false,
            output_sha256: hex64('a'),
            output_bytes: 1234,
            timeout_secs: Some(600),
            env_policy: "daemon-fixed".to_string(),
        }
    }

    fn shipping_receipt() -> DispatchReceipt {
        DispatchReceipt {
            schema_version: DISPATCH_SCHEMA_VERSION,
            workflow_id: "wf1".to_string(),
            adapter_kind: "claude-workflow".to_string(),
            adapter_version: "1".to_string(),
            transition: DispatchTransition::Implement,
            overview_phase: None,
            stage_id: Some(1),
            attempt_id: Some(1),
            task_id: "task-i".to_string(),
            plan_revision: "plan-r1".to_string(),
            baseline_commit: "base0".to_string(),
            expected_parent: "base0".to_string(),
            actual_result_commit: Some("c1".to_string()),
            verdict: Verdict::Ship,
            validations: vec![
                passing_validation("cargo-test", test_argv()),
                passing_validation("cargo-clippy", clippy_argv()),
            ],
            worktree_clean: true,
            summary_path: "/runs/task-i/reply.md".to_string(),
            summary_sha256: hex64('b'),
            summary_bytes: 4096,
        }
    }

    #[test]
    fn accepts_a_well_formed_shipping_receipt() {
        assert_eq!(
            verify_dispatch_receipt(&shipping_receipt(), &expected()),
            Ok(())
        );
    }

    #[test]
    fn round_trips_through_json() {
        let r = shipping_receipt();
        let json = serde_json::to_vec(&r).unwrap();
        let back: DispatchReceipt = serde_json::from_slice(&json).unwrap();
        assert_eq!(back, r);
    }

    #[test]
    fn rejects_schema_mismatch() {
        let mut r = shipping_receipt();
        r.schema_version = 999;
        assert!(matches!(
            verify_dispatch_receipt(&r, &expected()),
            Err(DispatchError::UnsupportedSchema(999))
        ));
    }

    #[test]
    fn rejects_each_identity_mismatch() {
        for mutate in [
            (|r: &mut DispatchReceipt| r.workflow_id = "other".into()) as fn(&mut DispatchReceipt),
            |r: &mut DispatchReceipt| r.plan_revision = "other".into(),
            |r: &mut DispatchReceipt| r.baseline_commit = "other".into(),
            |r: &mut DispatchReceipt| r.expected_parent = "other".into(),
            |r: &mut DispatchReceipt| r.task_id = "other".into(),
            |r: &mut DispatchReceipt| r.stage_id = Some(9),
            |r: &mut DispatchReceipt| r.attempt_id = Some(9),
        ] {
            let mut r = shipping_receipt();
            mutate(&mut r);
            assert!(
                matches!(
                    verify_dispatch_receipt(&r, &expected()),
                    Err(DispatchError::FieldMismatch { .. })
                ),
                "expected a field mismatch"
            );
        }
    }

    #[test]
    fn ship_requires_result_commit_and_clean_tree() {
        let mut r = shipping_receipt();
        r.actual_result_commit = None;
        assert!(matches!(
            verify_dispatch_receipt(&r, &expected()),
            Err(DispatchError::MissingResultCommit)
        ));

        let mut r = shipping_receipt();
        r.worktree_clean = false;
        assert!(matches!(
            verify_dispatch_receipt(&r, &expected()),
            Err(DispatchError::DirtyWorktree)
        ));
    }

    #[test]
    fn ship_requires_every_required_validation_to_pass() {
        // A required validation present but failing → rejected.
        let mut r = shipping_receipt();
        r.validations[0].exit_code = 1;
        assert!(matches!(
            verify_dispatch_receipt(&r, &expected()),
            Err(DispatchError::RequiredValidationFailed(_))
        ));

        // A required validation that timed out → rejected.
        let mut r = shipping_receipt();
        r.validations[1].timed_out = true;
        assert!(matches!(
            verify_dispatch_receipt(&r, &expected()),
            Err(DispatchError::RequiredValidationFailed(_))
        ));

        // A required validation simply absent → rejected.
        let mut r = shipping_receipt();
        r.validations.retain(|v| v.label != "cargo-clippy");
        assert!(matches!(
            verify_dispatch_receipt(&r, &expected()),
            Err(DispatchError::RequiredValidationFailed(_))
        ));
    }

    #[test]
    fn fix_first_receipt_need_not_pass_validations() {
        // A FIX-FIRST verdict is structurally valid even with a failing validation +
        // dirty tree + no result commit (it reports work that needs another round).
        let mut r = shipping_receipt();
        r.verdict = Verdict::FixFirst;
        r.actual_result_commit = None;
        r.worktree_clean = false;
        r.validations[0].exit_code = 1;
        assert_eq!(verify_dispatch_receipt(&r, &expected()), Ok(()));
    }

    #[test]
    fn rejects_oversized_summary_and_bad_hashes() {
        let mut r = shipping_receipt();
        r.summary_bytes = MAX_SUMMARY_BYTES + 1;
        assert!(matches!(
            verify_dispatch_receipt(&r, &expected()),
            Err(DispatchError::InvalidSummary(_))
        ));

        let mut r = shipping_receipt();
        r.summary_sha256 = "not-hex".to_string();
        assert!(matches!(
            verify_dispatch_receipt(&r, &expected()),
            Err(DispatchError::InvalidSummary(_))
        ));

        let mut r = shipping_receipt();
        r.validations[0].output_sha256 = "short".to_string();
        assert!(matches!(
            verify_dispatch_receipt(&r, &expected()),
            Err(DispatchError::InvalidValidation(_))
        ));
    }

    #[test]
    fn rejects_empty_argv_and_too_many_validations() {
        let mut r = shipping_receipt();
        r.validations[0].argv.clear();
        assert!(matches!(
            verify_dispatch_receipt(&r, &expected()),
            Err(DispatchError::InvalidValidation(_))
        ));

        let mut r = shipping_receipt();
        r.validations = (0..MAX_VALIDATIONS + 1)
            .map(|_| passing_validation("cargo-test", test_argv()))
            .collect();
        assert!(matches!(
            verify_dispatch_receipt(&r, &expected()),
            Err(DispatchError::TooManyValidations(_))
        ));
    }

    #[test]
    fn ship_rejects_a_required_validation_with_a_substituted_argv() {
        // F5.1: a record with the right LABEL but a substituted argv (e.g. `true`) must
        // NOT satisfy a required validation — command identity is checked, not the label.
        let mut r = shipping_receipt();
        r.validations[0] = ValidationRecord {
            argv: vec!["true".to_string()],
            ..passing_validation("cargo-test", vec!["true".to_string()])
        };
        assert!(matches!(
            verify_dispatch_receipt(&r, &expected()),
            Err(DispatchError::RequiredValidationFailed(_))
        ));
    }

    #[test]
    fn ship_rejects_a_result_commit_that_is_not_the_expected_lease_bound_commit() {
        // F5.2 (D8 cooperative claim): the receipt's claimed result commit must CROSS-CHECK
        // equal to the expected (lease-bound) result commit — not daemon git observation.
        let mut r = shipping_receipt();
        r.actual_result_commit = Some("forged-commit".to_string());
        assert!(matches!(
            verify_dispatch_receipt(&r, &expected()),
            Err(DispatchError::ResultCommitMismatch)
        ));
    }

    #[test]
    fn ship_implement_requires_a_configured_expected_result_commit() {
        // R2-6: with no expected result commit (no cooperative claim to cross-check
        // against), a SHIP implement cannot be confirmed — fail closed rather than accept
        // any non-empty actual.
        let r = shipping_receipt();
        let mut exp = expected();
        exp.expected_result_commit = None;
        assert!(matches!(
            verify_dispatch_receipt(&r, &exp),
            Err(DispatchError::ResultCommitMismatch)
        ));
    }

    #[test]
    fn ship_rejects_a_validation_run_in_a_different_cwd_or_env() {
        // R2-5: matching label + argv but a different cwd / env policy / timeout must NOT
        // satisfy a required validation.
        for tamper in [
            (|v: &mut ValidationRecord| v.cwd = "/tmp/empty".to_string())
                as fn(&mut ValidationRecord),
            |v: &mut ValidationRecord| v.env_policy = "attacker-env".to_string(),
            |v: &mut ValidationRecord| v.timeout_secs = None,
        ] {
            let mut r = shipping_receipt();
            tamper(&mut r.validations[0]); // the cargo-test record
            assert!(
                matches!(
                    verify_dispatch_receipt(&r, &expected()),
                    Err(DispatchError::RequiredValidationFailed(_))
                ),
                "a validation with a tampered cwd/env/timeout must be rejected"
            );
        }
    }
}
