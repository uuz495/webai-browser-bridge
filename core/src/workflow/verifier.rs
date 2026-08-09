//! S4 production workflow lease verifier — the daemon accept-boundary enforcement.
//!
//! This is the "production issuer/verifier" the design centers on. Unlike the S1
//! [`gate::lease::TestLeaseIssuer`] (MAC + audience + in-memory single-use only), it
//! binds every lease to the daemon's CURRENT authorized workflow state:
//!
//! * the common binding (workflow_id / approval_epoch / plan_revision /
//!   baseline_commit) must equal the live record (delta 2);
//! * an implement lease must target the stage the workflow is `StageReady` for, with
//!   `expected_parent` equal to the chain's expected parent (delta 4) and the
//!   human-approval + listed required receipts present;
//! * a review lease must target the stage whose implementation is in flight, naming
//!   that impl task (delta 9);
//! * an overview lease's phase must match the gate the workflow is waiting on;
//! * the jti is consumed in the DURABLE store, closing the cross-restart replay
//!   window (delta 7) that the in-memory set leaves open.
//!
//! ## D8 honesty (HARD constraint)
//! These checks constrain an *honest* same-uid caller; a malicious same-uid process
//! can read the signing key and forge a lease or edit the state directly. No claim of
//! cryptographic enforcement against a hostile same-uid agent.
//!
//! ## Atomicity note (v1)
//! `verify` consumes the jti and snapshots state under the store transaction lock, but
//! the matching machine transition (e.g. `begin_stage_impl`) runs afterward. If state
//! moves in between, that transition's own re-checks (phase / expected_parent) fail
//! closed (delta 8) — safe, at the cost of a burned jti. The wiring chunk tightens
//! this by performing verify + transition under one lock.
//!
//! ## Accept-boundary bindings the verifier alone cannot enforce (S6 wiring, D37)
//! Two claims require values the standalone verifier does not have — the daemon's
//! accept boundary MUST enforce them under the same workflow lock when it wires this
//! verifier into `api.rs`:
//! * **Implement `task_id` (F2.2)** — the verifier only requires it non-empty; S6 must
//!   bind `lease.task_id == the submitted task id` and durably reserve it
//!   (`WorkflowStore::reserve_task_id`) before `begin_stage_impl`.
//! * **Review `result_commit` (F2.3)** — the verifier checks only the in-flight impl
//!   task; S6 must observe the real repo HEAD and call
//!   `begin_stage_review(.., lease_result_commit, observed_head, ..)`, where the machine
//!   rejects `result_commit != observed_head` (F3.4). Until then a review lease's
//!   `result_commit` is not independently verified here.

use super::machine::{Phase, WorkflowRecord};
use super::receipt::{tuple_receipt_stem, ReceiptKind};
use super::registry::WorkflowRegistry;
use gate::lease::{
    check_intent_matches, verify_lease_token, Intent, LeaseClaims, LeaseError, LeaseTransition,
    LeaseVerifier, OverviewPhase, VerifiedLease,
};
use std::sync::Arc;

pub struct WorkflowLeaseVerifier {
    key: Arc<[u8]>,
    registry: Arc<WorkflowRegistry>,
}

impl WorkflowLeaseVerifier {
    pub fn new(key: Arc<[u8]>, registry: Arc<WorkflowRegistry>) -> Self {
        Self { key, registry }
    }

    /// Check the lease's binding against the current authorized state. Pure (no
    /// mutation); the caller holds the store transaction lock.
    fn check_binding(&self, claims: &LeaseClaims, rec: &WorkflowRecord) -> Result<(), LeaseError> {
        if claims.workflow_id != rec.workflow_id {
            return Err(mismatch("workflow_id"));
        }
        if claims.approval_epoch != rec.approval_epoch {
            return Err(mismatch("approval_epoch"));
        }
        if claims.plan_revision != rec.plan_revision {
            return Err(mismatch("plan_revision"));
        }
        if claims.baseline_commit != rec.baseline_commit {
            return Err(mismatch("baseline_commit"));
        }

        match &claims.transition {
            LeaseTransition::PlanReview { task_id } => {
                match rec.phase {
                    Phase::Draft => {}
                    _ => return Err(mismatch("phase is not Draft for plan review")),
                }
                if task_id.is_empty() {
                    return Err(mismatch("plan review lease is missing a task_id"));
                }
            }
            LeaseTransition::Implement {
                stage_id,
                attempt_id,
                expected_parent,
                task_id,
                required_receipts,
            } => {
                match rec.phase {
                    Phase::StageReady { stage_id: ready } if ready == *stage_id => {}
                    _ => return Err(mismatch("phase is not StageReady for this stage")),
                }
                // F2.2: the lease must name the implementation task it authorizes. The
                // verifier requires it non-empty (a context-free CLI mint leaves it
                // empty); the daemon accept boundary additionally binds it to the
                // submitted task id (`lease.task_id == submission.task_id`) and durably
                // reserves it under the workflow lock (S6 wiring) — see the module docs.
                if task_id.is_empty() {
                    return Err(mismatch("implement lease is missing a task_id"));
                }
                // The implement lease's parent must equal the commit the next attempt
                // actually builds on (F3.1: attempt_parent, which is the real HEAD —
                // the failed attempt's commit after a FIX-FIRST).
                if *expected_parent != rec.attempt_parent {
                    return Err(mismatch(
                        "expected_parent is not the current attempt parent",
                    ));
                }
                // F2.1: the lease must target the workflow's CURRENT attempt, so an
                // old attempt-N lease can't be replayed after a FIX-FIRST bumped the
                // attempt counter.
                if *attempt_id != rec.next_attempt {
                    return Err(mismatch("attempt_id is not the workflow's current attempt"));
                }
                // F2.6: the daemon independently requires the full mandatory authorization
                // set for the live tuple (plan-review + preexec-overview + human-approval),
                // not just whatever the lease self-declares.
                if !rec.auto_managed {
                    for kind in [
                        ReceiptKind::PlanReview,
                        ReceiptKind::PreexecOverview,
                        ReceiptKind::HumanApproval,
                    ] {
                        let stem = tuple_receipt_stem(kind, &rec.tuple());
                        if self.receipt_absent(&stem)? {
                            return Err(LeaseError::BindingMismatch(format!(
                                "mandatory receipt {stem:?} missing"
                            )));
                        }
                    }
                }
                for stem in required_receipts {
                    if self.receipt_absent(stem)? {
                        return Err(LeaseError::BindingMismatch(format!(
                            "required receipt {stem:?} missing"
                        )));
                    }
                }
            }
            LeaseTransition::Review {
                stage_id,
                impl_task_id,
                task_id,
                ..
            } => {
                if task_id.is_empty() {
                    return Err(mismatch("review lease is missing a task_id"));
                }
                match &rec.phase {
                    Phase::StageImplRunning {
                        stage_id: running,
                        task_id,
                        ..
                    } if running == stage_id && task_id == impl_task_id => {}
                    _ => {
                        return Err(mismatch(
                            "no matching in-flight implementation for this review",
                        ))
                    }
                }
            }
            // F2.4: the overview lease's bound commit must match the gate it targets —
            // pre-exec against the approved baseline, post-exec against the final chain head.
            LeaseTransition::Overview {
                phase,
                commit,
                task_id,
            } => {
                // Phase 0c item 3: the overview lease must name the overview task it authorizes.
                // The verifier requires it non-empty (a context-free CLI mint leaves it empty);
                // the daemon accept boundary additionally binds it to the submitted task id and
                // durably reserves it (single-use overview run), mirroring PlanReview/Review.
                if task_id.is_empty() {
                    return Err(mismatch("overview lease is missing a task_id"));
                }
                match (phase, &rec.phase) {
                    (OverviewPhase::PreExec, Phase::PlanReviewShip) => {
                        if *commit != rec.baseline_commit {
                            return Err(mismatch("pre-exec overview commit is not the baseline"));
                        }
                    }
                    (OverviewPhase::PostExec, Phase::ReadyForPostexec) => {
                        if *commit != rec.expected_parent {
                            return Err(mismatch(
                                "post-exec overview commit is not the final chain head",
                            ));
                        }
                    }
                    _ => return Err(mismatch("overview phase does not match the workflow gate")),
                }
            }
        }
        Ok(())
    }

    fn receipt_absent(&self, stem: &str) -> Result<bool, LeaseError> {
        match self.registry.store().get_receipt(stem) {
            Ok(found) => Ok(found.is_none()),
            // A store error fails closed (treat as a binding failure, never accept).
            Err(_) => Err(mismatch("receipt store error")),
        }
    }
}

impl LeaseVerifier for WorkflowLeaseVerifier {
    fn verify(&self, token: &str, intent: &Intent, now: u64) -> Result<VerifiedLease, LeaseError> {
        // 1. Crypto + structural claims (shared path).
        let claims = verify_lease_token(&self.key, token, now)?;
        // 2. Intent must match the transition kind.
        check_intent_matches(&claims, intent)?;
        // 3. Binding + durable single-use under the workflow transaction lock so the
        //    snapshot the binding is checked against cannot change mid-verify.
        let _txn = self.registry.store().lock_txn();
        // ISOLATION: resolve the machine BY the lease's workflow_id. A lease for A can only
        // ever resolve machine A; an id with no state-<id>.json fails closed ("unknown
        // workflow"). A store error also fails closed.
        let machine = self
            .registry
            .get_existing(&claims.workflow_id)
            .map_err(|_| mismatch("workflow store error"))?
            .ok_or_else(|| LeaseError::BindingMismatch("unknown workflow".to_string()))?;
        let rec = machine.snapshot();
        self.check_binding(&claims, &rec)?;
        // 4. Durable single-use LAST (GLOBAL jti set), so a failed binding never burns the
        //    jti and a consumed jti is rejected for ANY workflow (cross-workflow replay).
        match self.registry.store().consume_jti(&claims.jti) {
            Ok(true) => Ok(VerifiedLease { claims }),
            Ok(false) => Err(LeaseError::Replayed),
            Err(_) => Err(LeaseError::InvalidClaims), // store error → fail closed
        }
    }
}

fn mismatch(reason: &str) -> LeaseError {
    LeaseError::BindingMismatch(reason.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::machine::WorkflowMachine;
    use crate::workflow::receipt::Verdict;
    use crate::workflow::registry::WorkflowRegistry;
    use crate::workflow::store::WorkflowStore;
    use gate::lease::{mint_lease, LeaseRequest, LeaseTransition, OverviewPhase};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    // `mint_lease` stamps iat/nbf/exp with the real wall clock, so tests verify
    // against the real current time (mint happens microseconds earlier).
    fn now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    fn key() -> Arc<[u8]> {
        Arc::<[u8]>::from(vec![0x5a; 32])
    }

    fn setup_with_dir(
        total_stages: u32,
    ) -> (
        std::path::PathBuf,
        Arc<WorkflowRegistry>,
        Arc<WorkflowMachine>,
    ) {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "webai-wf-verifier-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let store = Arc::new(WorkflowStore::open(dir.clone()).unwrap());
        let registry = Arc::new(WorkflowRegistry::open(store).unwrap());
        // The registry caches the machine, so the verifier (which resolves by id) reads the
        // SAME in-memory record the test mutates.
        let machine = registry
            .activate("wf1", "plan-r1", "base0", total_stages)
            .unwrap();
        (dir, registry, machine)
    }

    fn setup(total_stages: u32) -> (Arc<WorkflowRegistry>, Arc<WorkflowMachine>) {
        let (_dir, registry, machine) = setup_with_dir(total_stages);
        (registry, machine)
    }

    fn approve(m: &WorkflowMachine) {
        m.record_plan_review(Verdict::Ship, "review").unwrap();
        m.record_preexec_overview(Verdict::Ship, "overview")
            .unwrap();
        m.record_human_approval("exit-plan-mode").unwrap();
    }

    fn implement_request() -> LeaseRequest {
        LeaseRequest {
            workflow_id: "wf1".to_string(),
            approval_epoch: 0,
            plan_revision: "plan-r1".to_string(),
            baseline_commit: "base0".to_string(),
            transition: LeaseTransition::Implement {
                stage_id: 1,
                attempt_id: 1,
                expected_parent: "base0".to_string(),
                task_id: "task-impl".to_string(),
                required_receipts: vec![],
            },
        }
    }

    fn plan_review_request(task_id: &str) -> LeaseRequest {
        LeaseRequest {
            workflow_id: "wf1".to_string(),
            approval_epoch: 0,
            plan_revision: "plan-r1".to_string(),
            baseline_commit: "base0".to_string(),
            transition: LeaseTransition::PlanReview {
                task_id: task_id.to_string(),
            },
        }
    }

    #[test]
    fn plan_review_lease_is_accepted_in_draft_and_rejected_after_ship() {
        let (registry, machine) = setup(1);
        let verifier = WorkflowLeaseVerifier::new(key(), registry);
        let token = mint_lease(
            &key(),
            plan_review_request("pr-1"),
            Duration::from_secs(300),
        );
        verifier
            .verify(&token, &Some("review".to_string()), now())
            .expect("plan-review lease is legal in Draft");

        machine.record_plan_review(Verdict::Ship, "review").unwrap();
        let stale = mint_lease(
            &key(),
            plan_review_request("pr-2"),
            Duration::from_secs(300),
        );
        assert!(matches!(
            verifier.verify(&stale, &Some("review".to_string()), now()),
            Err(LeaseError::BindingMismatch(_))
        ));
    }

    #[test]
    fn plan_review_lease_rejects_empty_task_id() {
        let (registry, _machine) = setup(1);
        let verifier = WorkflowLeaseVerifier::new(key(), registry);
        let token = mint_lease(&key(), plan_review_request(""), Duration::from_secs(300));
        assert!(matches!(
            verifier.verify(&token, &Some("review".to_string()), now()),
            Err(LeaseError::BindingMismatch(_))
        ));
    }

    #[test]
    fn accepts_a_correctly_bound_implement_lease_after_approval() {
        let (registry, machine) = setup(1);
        approve(&machine);
        let verifier = WorkflowLeaseVerifier::new(key(), registry);
        let token = mint_lease(&key(), implement_request(), Duration::from_secs(300));
        let verified = verifier
            .verify(&token, &Some("implement".to_string()), now())
            .expect("correctly bound implement lease");
        assert_eq!(verified.claims.workflow_id, "wf1");
    }

    #[test]
    fn rejects_implement_before_human_approval() {
        let (registry, machine) = setup(1);
        // Only the plan review passed; not approved → not StageReady{1}.
        machine.record_plan_review(Verdict::Ship, "review").unwrap();
        let verifier = WorkflowLeaseVerifier::new(key(), registry);
        let token = mint_lease(&key(), implement_request(), Duration::from_secs(300));
        assert!(matches!(
            verifier.verify(&token, &Some("implement".to_string()), now()),
            Err(LeaseError::BindingMismatch(_))
        ));
    }

    #[test]
    fn rejects_wrong_plan_revision_baseline_or_epoch() {
        let (registry, machine) = setup(1);
        approve(&machine);
        let verifier = WorkflowLeaseVerifier::new(key(), registry);
        for mutate in [
            |r: &mut LeaseRequest| r.plan_revision = "other".to_string(),
            |r: &mut LeaseRequest| r.baseline_commit = "other".to_string(),
            |r: &mut LeaseRequest| r.approval_epoch = 9,
        ] {
            let mut req = implement_request();
            mutate(&mut req);
            let token = mint_lease(&key(), req, Duration::from_secs(300));
            assert!(matches!(
                verifier.verify(&token, &Some("implement".to_string()), now()),
                Err(LeaseError::BindingMismatch(_))
            ));
        }
    }

    #[test]
    fn rejects_an_implement_lease_with_an_empty_task_id() {
        // F2.2: a context-free (CLI placeholder) implement lease has no task_id and is
        // rejected by the production verifier.
        let (registry, machine) = setup(1);
        approve(&machine);
        let verifier = WorkflowLeaseVerifier::new(key(), registry);
        let mut req = implement_request();
        if let LeaseTransition::Implement {
            ref mut task_id, ..
        } = req.transition
        {
            *task_id = String::new();
        }
        let token = mint_lease(&key(), req, Duration::from_secs(300));
        assert!(matches!(
            verifier.verify(&token, &Some("implement".to_string()), now()),
            Err(LeaseError::BindingMismatch(_))
        ));
    }

    #[test]
    fn rejects_wrong_expected_parent() {
        let (registry, machine) = setup(1);
        approve(&machine);
        let verifier = WorkflowLeaseVerifier::new(key(), registry);
        let mut req = implement_request();
        if let LeaseTransition::Implement {
            ref mut expected_parent,
            ..
        } = req.transition
        {
            *expected_parent = "WRONG".to_string();
        }
        let token = mint_lease(&key(), req, Duration::from_secs(300));
        assert!(matches!(
            verifier.verify(&token, &Some("implement".to_string()), now()),
            Err(LeaseError::BindingMismatch(_))
        ));
    }

    #[test]
    fn rejects_missing_required_receipt() {
        let (registry, machine) = setup(1);
        approve(&machine);
        let verifier = WorkflowLeaseVerifier::new(key(), registry);
        let mut req = implement_request();
        if let LeaseTransition::Implement {
            ref mut required_receipts,
            ..
        } = req.transition
        {
            required_receipts.push("nonexistent-receipt".to_string());
        }
        let token = mint_lease(&key(), req, Duration::from_secs(300));
        assert!(matches!(
            verifier.verify(&token, &Some("implement".to_string()), now()),
            Err(LeaseError::BindingMismatch(_))
        ));
    }

    #[test]
    fn durable_single_use_rejects_replay_even_after_reopen() {
        let (registry, machine) = setup(1);
        approve(&machine);
        let token = mint_lease(&key(), implement_request(), Duration::from_secs(300));
        {
            let verifier = WorkflowLeaseVerifier::new(key(), registry.clone());
            verifier
                .verify(&token, &Some("implement".to_string()), now())
                .expect("first use");
            assert!(matches!(
                verifier.verify(&token, &Some("implement".to_string()), now()),
                Err(LeaseError::Replayed)
            ));
        }
        // delta 7: a fresh verifier (daemon restart) still rejects the replay because
        // the jti is durable in the store.
        let verifier = WorkflowLeaseVerifier::new(key(), registry);
        assert!(matches!(
            verifier.verify(&token, &Some("implement".to_string()), now()),
            Err(LeaseError::Replayed)
        ));
    }

    #[test]
    fn review_lease_binds_to_in_flight_impl_task() {
        let (registry, machine) = setup(1);
        approve(&machine);
        machine
            .begin_stage_impl(1, "impl-1", "base0", true, "plan-r1")
            .unwrap();
        let verifier = WorkflowLeaseVerifier::new(key(), registry);
        let review = |impl_task_id: &str| LeaseRequest {
            workflow_id: "wf1".to_string(),
            approval_epoch: 0,
            plan_revision: "plan-r1".to_string(),
            baseline_commit: "base0".to_string(),
            transition: LeaseTransition::Review {
                stage_id: 1,
                impl_task_id: impl_task_id.to_string(),
                result_commit: "c1".to_string(),
                task_id: "rev-1".to_string(),
            },
        };
        // Wrong impl task id → rejected.
        let bad = mint_lease(&key(), review("other-task"), Duration::from_secs(300));
        assert!(matches!(
            verifier.verify(&bad, &Some("review".to_string()), now()),
            Err(LeaseError::BindingMismatch(_))
        ));
        // Correct impl task id → accepted.
        let good = mint_lease(&key(), review("impl-1"), Duration::from_secs(300));
        verifier
            .verify(&good, &Some("review".to_string()), now())
            .expect("review bound to the in-flight impl");
    }

    #[test]
    fn overview_phase_must_match_the_gate() {
        let (registry, machine) = setup(1);
        machine.record_plan_review(Verdict::Ship, "review").unwrap();
        let verifier = WorkflowLeaseVerifier::new(key(), registry);
        let overview = |phase: OverviewPhase| LeaseRequest {
            workflow_id: "wf1".to_string(),
            approval_epoch: 0,
            plan_revision: "plan-r1".to_string(),
            baseline_commit: "base0".to_string(),
            transition: LeaseTransition::Overview {
                phase,
                commit: "base0".to_string(),
                task_id: "ov-task".to_string(),
            },
        };
        // Pre-exec overview is valid right after the plan review SHIP.
        let pre = mint_lease(
            &key(),
            overview(OverviewPhase::PreExec),
            Duration::from_secs(300),
        );
        verifier
            .verify(&pre, &Some("overview".to_string()), now())
            .expect("pre-exec overview matches PlanReviewShip");
        // A post-exec overview at this point does not match the gate.
        let post = mint_lease(
            &key(),
            overview(OverviewPhase::PostExec),
            Duration::from_secs(300),
        );
        assert!(matches!(
            verifier.verify(&post, &Some("overview".to_string()), now()),
            Err(LeaseError::BindingMismatch(_))
        ));
    }

    #[test]
    fn overview_lease_rejects_empty_task_id() {
        // Phase 0c item 3: an overview lease with no task_id is rejected (mirrors plan-review /
        // implement). A context-free CLI mint leaves it empty.
        let (registry, machine) = setup(1);
        machine.record_plan_review(Verdict::Ship, "review").unwrap();
        let verifier = WorkflowLeaseVerifier::new(key(), registry);
        let token = mint_lease(
            &key(),
            LeaseRequest {
                workflow_id: "wf1".to_string(),
                approval_epoch: 0,
                plan_revision: "plan-r1".to_string(),
                baseline_commit: "base0".to_string(),
                transition: LeaseTransition::Overview {
                    phase: OverviewPhase::PreExec,
                    commit: "base0".to_string(),
                    task_id: String::new(),
                },
            },
            Duration::from_secs(300),
        );
        assert!(matches!(
            verifier.verify(&token, &Some("overview".to_string()), now()),
            Err(LeaseError::BindingMismatch(_))
        ));
    }

    #[test]
    fn force_reset_bumped_epoch_invalidates_a_pre_reset_lease() {
        // BLOCKING-2 (FIX-FIRST): a lease minted before force_reset_to_draft (epoch 0) must no
        // longer verify after the reset bumps the epoch to 1 — the binding's approval_epoch check
        // (which runs before the phase/transition checks) rejects the stale lease.
        let (registry, machine) = setup(1);
        approve(&machine); // StageReady{1}, epoch 0
        let token = mint_lease(&key(), implement_request(), Duration::from_secs(300));
        machine.force_reset_to_draft("operator unwedge").unwrap();
        assert_eq!(machine.snapshot().approval_epoch, 1);
        let verifier = WorkflowLeaseVerifier::new(key(), registry);
        assert!(matches!(
            verifier.verify(&token, &Some("implement".to_string()), now()),
            Err(LeaseError::BindingMismatch(_))
        ));
    }

    #[test]
    fn forged_mac_is_rejected_before_binding() {
        let (registry, machine) = setup(1);
        approve(&machine);
        let verifier = WorkflowLeaseVerifier::new(key(), registry);
        let other_key = Arc::<[u8]>::from(vec![0x11; 32]);
        let token = mint_lease(&other_key, implement_request(), Duration::from_secs(300));
        assert!(matches!(
            verifier.verify(&token, &Some("implement".to_string()), now()),
            Err(LeaseError::InvalidMac)
        ));
    }

    #[test]
    fn rejects_a_stale_attempt_after_fix_first_bumped_the_counter() {
        // F2.1: after a FIX-FIRST bumps next_attempt to 2, an attempt-1 implement lease
        // must no longer verify even though the stage/expected_parent are unchanged.
        let (registry, machine) = setup(1);
        approve(&machine);
        machine
            .begin_stage_impl(1, "impl-1", "base0", true, "plan-r1")
            .unwrap();
        machine
            .begin_stage_review(1, "impl-1", "c1a", "c1a", true, "plan-r1", "rev-1a")
            .unwrap();
        machine.record_stage_review(Verdict::FixFirst).unwrap();
        assert_eq!(machine.snapshot().next_attempt, 2);
        // F3.1: the next attempt builds on the failed attempt's commit.
        assert_eq!(machine.snapshot().attempt_parent, "c1a");

        let verifier = WorkflowLeaseVerifier::new(key(), registry);
        // The valid post-FIX-FIRST lease parents on c1a (the attempt parent); a stale
        // attempt_id with the SAME (correct) parent must still be rejected by F2.1.
        let lease = |attempt: u32| LeaseRequest {
            workflow_id: "wf1".to_string(),
            approval_epoch: 0,
            plan_revision: "plan-r1".to_string(),
            baseline_commit: "base0".to_string(),
            transition: LeaseTransition::Implement {
                stage_id: 1,
                attempt_id: attempt,
                expected_parent: "c1a".to_string(),
                task_id: "task-impl".to_string(),
                required_receipts: vec![],
            },
        };
        let stale = mint_lease(&key(), lease(1), Duration::from_secs(300));
        assert!(matches!(
            verifier.verify(&stale, &Some("implement".to_string()), now()),
            Err(LeaseError::BindingMismatch(_))
        ));
        let current = mint_lease(&key(), lease(2), Duration::from_secs(300));
        verifier
            .verify(&current, &Some("implement".to_string()), now())
            .expect("the current attempt verifies");
    }

    #[test]
    fn overview_commit_must_match_the_gate_commit() {
        // F2.4: a pre-exec overview lease's bound commit must equal the baseline.
        let (registry, machine) = setup(1);
        machine.record_plan_review(Verdict::Ship, "review").unwrap();
        let verifier = WorkflowLeaseVerifier::new(key(), registry);
        let overview = |commit: &str| LeaseRequest {
            workflow_id: "wf1".to_string(),
            approval_epoch: 0,
            plan_revision: "plan-r1".to_string(),
            baseline_commit: "base0".to_string(),
            transition: LeaseTransition::Overview {
                phase: OverviewPhase::PreExec,
                commit: commit.to_string(),
                task_id: "ov-task".to_string(),
            },
        };
        let wrong = mint_lease(
            &key(),
            overview("not-the-baseline"),
            Duration::from_secs(300),
        );
        assert!(matches!(
            verifier.verify(&wrong, &Some("overview".to_string()), now()),
            Err(LeaseError::BindingMismatch(_))
        ));
        let right = mint_lease(&key(), overview("base0"), Duration::from_secs(300));
        verifier
            .verify(&right, &Some("overview".to_string()), now())
            .expect("pre-exec overview commit matches the baseline");
    }

    #[test]
    fn rejects_implement_when_a_mandatory_pre_exec_receipt_is_missing() {
        // F2.6: even at StageReady{1}, a forged/deleted plan-review receipt is caught —
        // the daemon computes the mandatory set independently of the lease.
        let (dir, registry, machine) = setup_with_dir(1);
        approve(&machine);
        // Simulate same-uid deletion of a mandatory receipt (the cooperative limitation
        // this independent check defends an honest daemon against).
        let stem = crate::workflow::receipt::tuple_receipt_stem(
            ReceiptKind::PlanReview,
            &machine.snapshot().tuple(),
        );
        std::fs::remove_file(dir.join("receipts").join(format!("{stem}.json"))).unwrap();

        let verifier = WorkflowLeaseVerifier::new(key(), registry);
        let lease = mint_lease(&key(), implement_request(), Duration::from_secs(300));
        assert!(matches!(
            verifier.verify(&lease, &Some("implement".to_string()), now()),
            Err(LeaseError::BindingMismatch(_))
        ));
    }
}
