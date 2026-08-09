//! S6 orchestration: derive a BOUND lease request from the live workflow record.
//!
//! The daemon accept boundary (D49) only accepts an implement/review/overview lease whose
//! claims match the live `WorkflowRecord` exactly (workflow_id / approval_epoch /
//! plan_revision / baseline_commit + the per-transition stage/attempt/parent/phase checks).
//! The cooperative `webai-implement` CLI mints a CONTEXT-FREE placeholder lease, which the
//! `WorkflowLeaseVerifier` rejects. This module is the workflow-aware orchestrator's brain:
//! given the live record (fetched from `GET /v1/workflow/status`) and a freshly chosen task
//! id, it builds the exact `LeaseRequest` the verifier will accept, so the orchestrator can
//! mint it (with the shared signing key) and hand the token + task id to the executor via
//! `--workflow-lease` / `--workflow-task-id`.
//!
//! Honesty (D8): minting still uses the same-uid-readable signing key, so this is
//! bar-raising + audit, not cryptographic non-mintability against a malicious same-uid
//! actor — identical to every other lease in this system.

use super::machine::{Phase, WorkflowRecord};
use gate::lease::{LeaseRequest, LeaseTransition, OverviewPhase};

/// Maximum length of a bound workflow task id (matches the daemon accept boundary).
pub const MAX_TASK_ID_LEN: usize = 128;

/// Why a bound lease could not be derived from the current workflow state.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum OrchestrateError {
    #[error("the workflow is in phase {phase} which does not accept a {intent} lease")]
    WrongPhase { phase: String, intent: String },
    #[error("a {intent} lease needs a non-empty {field}")]
    Missing {
        intent: &'static str,
        field: &'static str,
    },
    #[error("task_id must be 1..=128 ASCII [A-Za-z0-9_-] characters")]
    InvalidTaskId(String),
    #[error("unknown transition intent {0:?} (expected implement|review|overview)")]
    UnknownIntent(String),
}

/// Validate a bound implement task id at the LIBRARY layer (review R-prereq-2 defense-in-depth):
/// the exact charset/length the daemon accept boundary enforces, so even a non-CLI caller cannot
/// construct a `LeaseRequest` whose `task_id` the daemon would reject (and burn the lease on).
pub fn validate_task_id(task_id: &str) -> Result<(), OrchestrateError> {
    let valid = !task_id.is_empty()
        && task_id.len() <= MAX_TASK_ID_LEN
        && task_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if valid {
        Ok(())
    } else {
        Err(OrchestrateError::InvalidTaskId(task_id.to_string()))
    }
}

/// Build the BOUND implement-lease request for the workflow's current ready stage. Mirrors
/// `WorkflowLeaseVerifier`'s Implement checks: phase must be `StageReady{stage}`, the lease's
/// `attempt_id` is the record's `next_attempt`, and `expected_parent` is the record's
/// `attempt_parent` (F3.1 — the real next-attempt parent). `task_id` is the orchestrator's
/// freshly chosen id (also sent as `--workflow-task-id`). `required_receipts` is left empty —
/// the daemon independently requires the mandatory plan-review/preexec/human-approval set.
pub fn implement_lease_request(
    record: &WorkflowRecord,
    task_id: &str,
) -> Result<LeaseRequest, OrchestrateError> {
    // Full charset/length validation (not just non-empty) so the derived lease's task_id is one
    // the daemon accept boundary will accept — the library self-protects, independent of any CLI.
    validate_task_id(task_id)?;
    let stage_id = match record.phase {
        Phase::StageReady { stage_id } => stage_id,
        ref other => {
            return Err(OrchestrateError::WrongPhase {
                phase: format!("{other:?}"),
                intent: "implement".to_string(),
            })
        }
    };
    Ok(LeaseRequest {
        workflow_id: record.workflow_id.clone(),
        approval_epoch: record.approval_epoch,
        plan_revision: record.plan_revision.clone(),
        baseline_commit: record.baseline_commit.clone(),
        transition: LeaseTransition::Implement {
            stage_id,
            attempt_id: record.next_attempt,
            expected_parent: record.attempt_parent.clone(),
            task_id: task_id.to_string(),
            required_receipts: Vec::new(),
        },
    })
}

/// Build the BOUND review-lease request for the in-flight implementation. Mirrors the
/// verifier's Review checks. In `Draft`, this derives a plan-review lease bound to
/// `task_id`. In `StageImplRunning`, this derives a stage-review lease bound to
/// `task_id` and requires `result_commit`.
pub fn review_lease_request(
    record: &WorkflowRecord,
    task_id: &str,
    result_commit: &str,
) -> Result<LeaseRequest, OrchestrateError> {
    match &record.phase {
        Phase::Draft => {
            validate_task_id(task_id)?;
            Ok(LeaseRequest {
                workflow_id: record.workflow_id.clone(),
                approval_epoch: record.approval_epoch,
                plan_revision: record.plan_revision.clone(),
                baseline_commit: record.baseline_commit.clone(),
                transition: LeaseTransition::PlanReview {
                    task_id: task_id.to_string(),
                },
            })
        }
        Phase::StageImplRunning {
            stage_id,
            task_id: impl_task_id,
            ..
        } => {
            // Item 4: the StageImplRunning (stage-review) branch must validate the bound review
            // task id at the library layer too, matching the Draft (plan-review) branch above, so
            // a malformed task_id is rejected at request time instead of burning a lease at the
            // daemon accept boundary.
            validate_task_id(task_id)?;
            if result_commit.is_empty() {
                return Err(OrchestrateError::Missing {
                    intent: "review",
                    field: "result_commit",
                });
            }
            Ok(LeaseRequest {
                workflow_id: record.workflow_id.clone(),
                approval_epoch: record.approval_epoch,
                plan_revision: record.plan_revision.clone(),
                baseline_commit: record.baseline_commit.clone(),
                transition: LeaseTransition::Review {
                    stage_id: *stage_id,
                    impl_task_id: impl_task_id.clone(),
                    result_commit: result_commit.to_string(),
                    task_id: task_id.to_string(),
                },
            })
        }
        other => Err(OrchestrateError::WrongPhase {
            phase: format!("{other:?}"),
            intent: "review".to_string(),
        }),
    }
}

/// Build the BOUND overview-lease request. The phase + bound commit are determined by the
/// record (delta 9 / F2.4): pre-exec overview is valid at `PlanReviewShip` and binds the
/// baseline commit; post-exec overview is valid at `ReadyForPostexec` and binds the final
/// chain head (`expected_parent`). `task_id` is the orchestrator's freshly chosen id (also sent
/// as `--workflow-task-id`); the daemon binds + reserves it so an overview run is single-use
/// (Phase 0c item 3).
pub fn overview_lease_request(
    record: &WorkflowRecord,
    task_id: &str,
) -> Result<LeaseRequest, OrchestrateError> {
    // Full charset/length validation (not just non-empty) so the derived lease's task_id is one
    // the daemon accept boundary will accept — the library self-protects, independent of any CLI.
    validate_task_id(task_id)?;
    let (phase, commit) = match record.phase {
        Phase::PlanReviewShip => (OverviewPhase::PreExec, record.baseline_commit.clone()),
        Phase::ReadyForPostexec => (OverviewPhase::PostExec, record.expected_parent.clone()),
        ref other => {
            return Err(OrchestrateError::WrongPhase {
                phase: format!("{other:?}"),
                intent: "overview".to_string(),
            })
        }
    };
    Ok(LeaseRequest {
        workflow_id: record.workflow_id.clone(),
        approval_epoch: record.approval_epoch,
        plan_revision: record.plan_revision.clone(),
        baseline_commit: record.baseline_commit.clone(),
        transition: LeaseTransition::Overview {
            phase,
            commit,
            task_id: task_id.to_string(),
        },
    })
}

/// Dispatch by intent string (the `webai-implement --mode` value). `result_commit` is only
/// consulted for review.
pub fn bound_lease_request(
    record: &WorkflowRecord,
    intent: &str,
    task_id: &str,
    result_commit: Option<&str>,
) -> Result<LeaseRequest, OrchestrateError> {
    match intent {
        "implement" => implement_lease_request(record, task_id),
        "review" => review_lease_request(record, task_id, result_commit.unwrap_or("")),
        "overview" => overview_lease_request(record, task_id),
        other => Err(OrchestrateError::UnknownIntent(other.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::machine::WorkflowMachine;
    use crate::workflow::receipt::Verdict;
    use crate::workflow::registry::WorkflowRegistry;
    use crate::workflow::store::WorkflowStore;
    use crate::workflow::verifier::WorkflowLeaseVerifier;
    use gate::lease::{mint_lease, LeaseVerifier};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    fn key() -> Arc<[u8]> {
        Arc::<[u8]>::from(vec![0x5a; 32])
    }

    fn setup(total_stages: u32) -> (Arc<WorkflowRegistry>, Arc<WorkflowMachine>) {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "webai-wf-orch-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let store = Arc::new(WorkflowStore::open(dir).unwrap());
        let registry = Arc::new(WorkflowRegistry::open(store).unwrap());
        // The registry caches the machine, so the verifier resolves the SAME Arc by id.
        let machine = registry
            .activate("wf-o", "plan-o", "base-o", total_stages)
            .unwrap();
        (registry, machine)
    }

    fn verifier(registry: Arc<WorkflowRegistry>) -> WorkflowLeaseVerifier {
        WorkflowLeaseVerifier::new(key(), registry)
    }

    /// The whole point: a request derived from the live record, minted with the shared key,
    /// is ACCEPTED by the same verifier the daemon uses. (The placeholder CLI lease is not.)
    #[test]
    fn implement_request_round_trips_through_the_verifier_at_stage_ready() {
        let (registry, machine) = setup(1);
        machine.record_plan_review(Verdict::Ship, "r").unwrap();
        machine.record_preexec_overview(Verdict::Ship, "o").unwrap();
        machine.record_human_approval("h").unwrap();
        let req = implement_lease_request(&machine.snapshot(), "wf-task-1").unwrap();
        let token = mint_lease(&key(), req, Duration::from_secs(300));
        let v = verifier(registry);
        v.verify(&token, &Some("implement".to_string()), now())
            .expect("a bound implement lease must be accepted at StageReady");
    }

    #[test]
    fn review_request_round_trips_through_the_verifier_for_the_in_flight_impl() {
        let (registry, machine) = setup(1);
        machine.record_plan_review(Verdict::Ship, "r").unwrap();
        machine.record_preexec_overview(Verdict::Ship, "o").unwrap();
        machine.record_human_approval("h").unwrap();
        assert!(matches!(
            review_lease_request(&machine.snapshot(), "rev-before-impl", ""),
            Err(OrchestrateError::WrongPhase { .. })
        ));
        machine
            .begin_stage_impl(1, "impl-1", "base-o", true, "plan-o")
            .unwrap();
        let req = review_lease_request(&machine.snapshot(), "rev-1", "result-commit-x").unwrap();
        let token = mint_lease(&key(), req, Duration::from_secs(300));
        let v = verifier(registry);
        v.verify(&token, &Some("review".to_string()), now())
            .expect("a bound review lease must be accepted for the in-flight impl");
    }

    #[test]
    fn overview_request_round_trips_at_the_pre_exec_gate() {
        let (registry, machine) = setup(1);
        machine.record_plan_review(Verdict::Ship, "r").unwrap();
        let req = overview_lease_request(&machine.snapshot(), "ov-task").unwrap();
        let token = mint_lease(&key(), req, Duration::from_secs(300));
        let v = verifier(registry);
        v.verify(&token, &Some("overview".to_string()), now())
            .expect("a bound pre-exec overview lease must be accepted at PlanReviewShip");
    }

    #[test]
    fn requests_are_refused_for_the_wrong_phase_or_missing_inputs() {
        let (_registry, machine) = setup(1);
        // Draft: implement/overview are wrong-phase; review mints a plan-review lease.
        let rec = machine.snapshot();
        assert!(matches!(
            implement_lease_request(&rec, "t"),
            Err(OrchestrateError::WrongPhase { .. })
        ));
        let plan_review = review_lease_request(&rec, "plan-review-1", "").unwrap();
        assert!(matches!(
            plan_review.transition,
            LeaseTransition::PlanReview { .. }
        ));
        assert!(matches!(
            overview_lease_request(&rec, "ov-task"),
            Err(OrchestrateError::WrongPhase { .. })
        ));
        // Empty/invalid implement task id is rejected at the library layer.
        assert!(matches!(
            implement_lease_request(&rec, ""),
            Err(OrchestrateError::InvalidTaskId(_))
        ));
        // Drive to StageReady, then review needs a result_commit.
        machine.record_plan_review(Verdict::Ship, "r").unwrap();
        machine.record_preexec_overview(Verdict::Ship, "o").unwrap();
        machine.record_human_approval("h").unwrap();
        assert!(matches!(
            review_lease_request(&machine.snapshot(), "rev-stage-ready", ""),
            Err(OrchestrateError::WrongPhase { .. })
        ));
        machine
            .begin_stage_impl(1, "impl-1", "base-o", true, "plan-o")
            .unwrap();
        assert!(matches!(
            review_lease_request(&machine.snapshot(), "rev-1", ""),
            Err(OrchestrateError::Missing { .. })
        ));

        let (_store, remediation) = setup(1);
        remediation.record_plan_review(Verdict::Ship, "r").unwrap();
        remediation
            .record_preexec_overview(Verdict::Ship, "o")
            .unwrap();
        remediation.record_human_approval("h").unwrap();
        remediation
            .begin_stage_impl(1, "impl-r", "base-o", true, "plan-o")
            .unwrap();
        remediation
            .begin_stage_review(1, "impl-r", "c1", "c1", true, "plan-o", "rev-r")
            .unwrap();
        remediation.record_stage_review(Verdict::Ship).unwrap();
        remediation
            .record_postexec_overview(Verdict::FixFirst, "plan-o", "post")
            .unwrap();
        assert!(matches!(
            review_lease_request(&remediation.snapshot(), "plan-review-rem", ""),
            Err(OrchestrateError::WrongPhase { .. })
        ));
        assert!(matches!(
            bound_lease_request(&machine.snapshot(), "bogus", "t", None),
            Err(OrchestrateError::UnknownIntent(_))
        ));
    }

    /// R-prereq-2 boundary matrix: lock the library validator to the exact charset/length the
    /// daemon accept boundary (`validate_workflow_task_id` in api.rs) and the CLI validators
    /// enforce, so the three stay in lock-step.
    #[test]
    fn validate_task_id_boundary_matrix() {
        // Accepted: full charset, length 1, length 128.
        for ok in [
            "a",
            "Z",
            "0",
            "_",
            "-",
            "abcABC012_-",
            "task-1234567890",
            &"x".repeat(MAX_TASK_ID_LEN),
        ] {
            assert!(validate_task_id(ok).is_ok(), "should accept {ok:?}");
        }
        // Rejected: empty, length 129, and any byte outside [A-Za-z0-9_-].
        let too_long = "x".repeat(MAX_TASK_ID_LEN + 1);
        for bad in [
            "",
            too_long.as_str(),
            "a/b",
            "a.b",
            "a b",
            "a:b",
            "a\nb",
            "héllo",
            "../escape",
        ] {
            assert!(
                matches!(
                    validate_task_id(bad),
                    Err(OrchestrateError::InvalidTaskId(_))
                ),
                "should reject {bad:?}"
            );
        }
    }

    /// Item 4: a stage-review lease request (StageImplRunning branch) with a malformed task_id is
    /// rejected at REQUEST time (mirrors the plan-review/implement branches), so a bad id never
    /// reaches the daemon accept boundary and burns a single-use lease.
    #[test]
    fn stage_review_request_rejects_an_invalid_task_id() {
        let (_registry, machine) = setup(1);
        machine.record_plan_review(Verdict::Ship, "r").unwrap();
        machine.record_preexec_overview(Verdict::Ship, "o").unwrap();
        machine.record_human_approval("h").unwrap();
        machine
            .begin_stage_impl(1, "impl-1", "base-o", true, "plan-o")
            .unwrap();
        // In StageImplRunning a malformed review task_id is rejected (not WrongPhase/Missing).
        assert!(matches!(
            review_lease_request(&machine.snapshot(), "bad id", "result-commit-x"),
            Err(OrchestrateError::InvalidTaskId(_))
        ));
        assert!(matches!(
            review_lease_request(&machine.snapshot(), "../escape", "result-commit-x"),
            Err(OrchestrateError::InvalidTaskId(_))
        ));
        // A valid id still builds the Review transition.
        assert!(matches!(
            review_lease_request(&machine.snapshot(), "rev-1", "result-commit-x")
                .unwrap()
                .transition,
            LeaseTransition::Review { .. }
        ));
    }

    /// Item 3: an overview lease request with a malformed task_id is rejected at request time.
    #[test]
    fn overview_request_rejects_an_invalid_task_id() {
        let (_registry, machine) = setup(1);
        machine.record_plan_review(Verdict::Ship, "r").unwrap();
        assert!(matches!(
            overview_lease_request(&machine.snapshot(), ""),
            Err(OrchestrateError::InvalidTaskId(_))
        ));
        assert!(matches!(
            overview_lease_request(&machine.snapshot(), "bad id"),
            Err(OrchestrateError::InvalidTaskId(_))
        ));
        // A valid id builds an Overview transition with the bound task id.
        assert!(matches!(
            overview_lease_request(&machine.snapshot(), "ov-task")
                .unwrap()
                .transition,
            LeaseTransition::Overview { .. }
        ));
    }
}
